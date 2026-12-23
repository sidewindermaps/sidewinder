//! Where a time-bounded tree reaches in time: points along the streets it
//! reached, each with the riding time of the traveller's own route there, or
//! a lower bound on it where the search stopped before settling it, or where
//! /v1/route could take another route there.

use super::heap::Oct;
use super::{Pages, SearchControl, SearchStopped, Snap, Tree, portion, sides};
use crate::cost::{INF, Metric, MetricReader};
use crate::geo::{haversine, interpolate, line_at_most, longitude_delta, to_deg};
use crate::graph::{Graph, NONE};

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

#[derive(Clone, Copy)]
struct EdgeDirTiming {
    usable: bool,
    secs: f32,
    entry: f32,
}

/// Points about every `step` metres along a stretch, appended to `out` via `map`.
/// Returns total polyline length.
fn sample_edge_along<T>(
    g: &Graph,
    e: u32,
    step: f64,
    out: &mut Vec<T>,
    space: &mut Along,
    control: &SearchControl,
    mut map: impl FnMut(f64, [f64; 2], u32) -> T,
) -> Result<f64, SearchStopped> {
    if !step.is_finite() || step <= 0.0 {
        return Ok(0.0);
    }
    let raw_pts = g.edge_points(e as usize);
    if raw_pts.is_empty() {
        return Ok(0.0);
    }
    if raw_pts.len() == 2 {
        let p0 = [to_deg(raw_pts[0][0]), to_deg(raw_pts[0][1])];
        let p1 = [to_deg(raw_pts[1][0]), to_deg(raw_pts[1][1])];
        let total = haversine(p0, p1);
        let raw = (total / step).ceil();
        if !raw.is_finite() {
            return Ok(total);
        }
        let n = (raw as usize).clamp(1, 10_000_000);
        let dlo = longitude_delta(p0[0], p1[0]);
        let dla = p1[1] - p0[1];
        let simple = p0[0] > -180.0 && p0[0] <= 180.0 && (p0[0] + dlo) > -180.0 && (p0[0] + dlo) <= 180.0;
        out.reserve(n + 1);
        for k in 0..=n {
            if k % 4096 == 0 {
                control.request_result()?;
            }
            let at = total * k as f64 / n as f64;
            let t = if total <= 0.0 { 0.0 } else { (at / total).clamp(0.0, 1.0) };
            let point = if simple { [p0[0] + dlo * t, p0[1] + dla * t] } else { interpolate(p0, p1, t) };
            out.push(map(t, point, 0));
        }
        return Ok(total);
    }
    let Along { points, lens } = space;
    points.clear();
    points.extend(raw_pts.iter().map(|p| [to_deg(p[0]), to_deg(p[1])]));
    lens.clear();
    lens.extend(points.windows(2).map(|w| haversine(w[0], w[1])));
    let total: f64 = lens.iter().sum();
    let raw = (total / step).ceil();
    if !raw.is_finite() {
        return Ok(total);
    }
    let n = (raw as usize).clamp(1, 10_000_000);
    let (mut seg, mut before) = (0usize, 0.0);
    out.reserve(n + 1);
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
        out.push(map(if total > 0.0 { (at / total).clamp(0.0, 1.0) } else { 0.0 }, point, seg as u32));
    }
    Ok(total)
}

/// Points about every `step` metres along a stretch, its ends included:
/// (share of its length, point, segment). Returns total polyline length.
fn along(g: &Graph, e: u32, step: f64, out: &mut Vec<(f64, [f64; 2], u32)>, space: &mut Along, control: &SearchControl) -> Result<f64, SearchStopped> {
    out.clear();
    sample_edge_along(g, e, step, out, space, control, |t, point, seg| (t, point, seg))
}

/// Sample points alone (without frac/seg) along a stretch, for `beside`.
fn along_points(g: &Graph, e: u32, step: f64, out: &mut Vec<[f64; 2]>, space: &mut Along, control: &SearchControl) -> Result<(), SearchStopped> {
    out.clear();
    sample_edge_along(g, e, step, out, space, control, |_, point, _| point)?;
    Ok(())
}

/// The bound's search result (`Tree::unsettled_bound`): the earliest any route
/// could enter each unsettled direction within `seconds`. Reused across
/// widening iterations and handed directly to `timed_streets` so it is never
/// recomputed on the same tree.
pub struct Earliest {
    pages: Option<Pages<f32>>,
    heap: Oct<u32>,
    /// Whether `pages` holds valid entries for this search (false when finished).
    active: bool,
    entered: usize,
}

impl Earliest {
    #[inline]
    fn get(&self, de: u32) -> f32 {
        if self.active
            && let Some(pages) = &self.pages
        {
            pages.get(de)
        } else {
            INF
        }
    }

    fn reached(&self) -> impl Iterator<Item = u32> + '_ {
        let active = self.active;
        self.pages
            .iter()
            .filter(move |_| active)
            .flat_map(|p| p.written().filter(|(_, t)| t.is_finite()).map(|(de, _)| de))
    }
}

/// Precomputed auxiliary searches that `timed_streets_with_hints` can reuse
/// directly instead of recomputing.
#[derive(Default)]
pub struct TimedHints {
    /// Result of the last `Tree::unsettled_bound` on this tree, unchanged since.
    pub earliest: Option<Earliest>,
    /// `Fastest::new` on the same `(g, m, src, seconds)`, if computed in parallel.
    pub fastest: Option<Fastest>,
    /// Whether `CapCheck::tree` was already searched with `forward_time_capped`.
    pub direct_searched: bool,
}

impl TimedHints {
    /// Whether `timed_streets_into_parallel` has every auxiliary tree it needs
    /// to fan out across worker threads instead of falling back to
    /// single-threaded `timed_streets_with_hints`.
    pub fn can_parallel(&self, m: &Metric, how: Sampling, has_cap: bool) -> bool {
        let calm = m.p.detour_cap > 0.0 && has_cap;
        let long = m.p.long_leg_weight > 1.0 && how.top_speed * f64::from(how.seconds) >= f64::from(m.p.long_leg_m);
        (!calm || self.direct_searched) && (!long || self.fastest.is_some())
    }
}

/// The least riding time from a start to anywhere, with turn rules aside: no
/// route there takes less, whatever model chose it (Calm's distance cap can
/// give a place a route of its retries', `plan::capped`).
pub struct Fastest {
    /// The earliest entry (forward) or exit (backward) to each direction, seconds (within the bound).
    entry: Pages<f32>,
    edge: u32,
    frac: f64,
    backward: bool,
    pub settled: usize,
    pub stopped: Option<SearchStopped>,
}

impl Fastest {
    /// Every direction a traveller could enter within `bound` seconds of `src`.
    pub fn new(g: &Graph, m: &Metric, src: &Snap, bound: f32, control: &SearchControl) -> Fastest {
        let own_ends = m.is_car().then(|| crate::car::Ends::from(m, src.edge));
        Self::new_with_ends(g, m, src, bound, own_ends.as_ref(), control)
    }

    /// `new`, using an already-computed `car::Ends` set for car metrics.
    pub fn new_with_ends(g: &Graph, m: &Metric, src: &Snap, bound: f32, car_ends: Option<&crate::car::Ends>, control: &SearchControl) -> Fastest {
        Self::build(g, m, src, bound, car_ends, false, control)
    }

    /// Backward mirror of [`Self::new`]: every direction from which a traveller
    /// could reach `dst` within `bound` seconds, ignoring turn delays.
    pub fn new_backward(g: &Graph, m: &Metric, dst: &Snap, bound: f32, control: &SearchControl) -> Fastest {
        let own_ends = m.is_car().then(|| crate::car::Ends::to(m, dst.edge));
        Self::new_backward_with_ends(g, m, dst, bound, own_ends.as_ref(), control)
    }

    /// `new_backward`, using an already-computed `car::Ends` set for car metrics.
    pub fn new_backward_with_ends(g: &Graph, m: &Metric, dst: &Snap, bound: f32, car_ends: Option<&crate::car::Ends>, control: &SearchControl) -> Fastest {
        Self::build(g, m, dst, bound, car_ends, true, control)
    }

    fn build(g: &Graph, m: &Metric, anchor: &Snap, bound: f32, car_ends: Option<&crate::car::Ends>, backward: bool, control: &SearchControl) -> Fastest {
        let car = m.is_car();
        let mut entry = Pages::new(g.n_edges() * 2, INF);
        entry.reset();
        let mut heap = Oct::new();
        let mut reader = m.fast_reader();
        let admits = |de: u32| !car || car_ends.is_none_or(|ends| ends.admits(g, de));
        let e = anchor.edge;
        let seeds = if backward {
            [(e * 2, anchor.frac), (e * 2 + 1, 1.0 - anchor.frac)]
        } else {
            [(e * 2, 1.0 - anchor.frac), (e * 2 + 1, anchor.frac)]
        };
        for (de, share) in seeds {
            if !admits(de) {
                continue;
            }
            let (w, secs) = reader.weight_and_seconds(de);
            if w.is_finite() {
                let at = portion(secs, share);
                if at <= bound {
                    let v = if backward { g.tail(de) } else { g.head(de) };
                    for &oa in g.out_arcs(v) {
                        let o = if backward { oa ^ 1 } else { oa };
                        if at < entry.get(o) && admits(o) && reader.usable(o) {
                            entry.set(o, at);
                            heap.push(at, o);
                        }
                    }
                }
            }
        }
        let mut settled = 0;
        let mut stopped = None;
        let mut work = control.batch();
        while let Some((t, de)) = heap.pop() {
            if t > entry.get(de) {
                continue;
            }
            stopped = work.settle(settled);
            if stopped.is_some() {
                break;
            }
            settled += 1;
            let out = t + reader.seconds(de);
            if out <= bound {
                let v = if backward { g.tail(de) } else { g.head(de) };
                for &oa in g.out_arcs(v) {
                    let o = if backward { oa ^ 1 } else { oa };
                    if out < entry.get(o) && admits(o) && reader.usable(o) {
                        entry.set(o, out);
                        heap.push(out, o);
                    }
                }
            }
        }
        Fastest {
            entry,
            edge: e,
            frac: anchor.frac,
            backward,
            settled,
            stopped,
        }
    }

    /// The directions entered (forward) or exited (backward) within the bound.
    pub fn reached(&self) -> impl Iterator<Item = u32> + '_ {
        self.entry.written().filter(|(_, v)| v.is_finite()).map(|(de, _)| de)
    }

    /// The earliest anyone could be `frac` along stretch `e` (INF past the bound).
    pub fn at(&self, m: &Metric, e: u32, frac: f64) -> f32 {
        let mut best = INF;
        let dirs = if self.backward {
            [(e * 2, 1.0 - frac), (e * 2 + 1, frac)]
        } else {
            [(e * 2, frac), (e * 2 + 1, 1.0 - frac)]
        };
        for (de, share) in dirs {
            if m.usable(de) {
                let whole = m.seconds(de);
                best = best.min(self.entry.get(de) + portion(whole, share));
                // Straight along the anchor's own street.
                if e == self.edge {
                    let ahead = if self.backward {
                        if de & 1 == 0 { self.frac - frac } else { frac - self.frac }
                    } else if de & 1 == 0 {
                        frac - self.frac
                    } else {
                        self.frac - frac
                    };
                    if ahead >= 0.0 {
                        best = best.min(portion(whole, ahead));
                    }
                }
            }
        }
        best
    }

    /// `at`, using already-fetched `(usable, seconds, entry)` for both directions of `e`.
    #[inline]
    fn at_edge(&self, e: u32, frac: f64, dirs: [EdgeDirTiming; 2]) -> f32 {
        let mut best = INF;
        for (k, dir) in dirs.iter().enumerate() {
            if dir.usable {
                let share = if self.backward {
                    if k == 0 { 1.0 - frac } else { frac }
                } else if k == 0 {
                    frac
                } else {
                    1.0 - frac
                };
                best = best.min(dir.entry + portion(dir.secs, share));
                if e == self.edge {
                    let ahead = if self.backward {
                        if k == 0 { self.frac - frac } else { frac - self.frac }
                    } else if k == 0 {
                        frac - self.frac
                    } else {
                        self.frac - frac
                    };
                    if ahead >= 0.0 {
                        best = best.min(portion(dir.secs, ahead));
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

/// Per-edge cached arrival data for `aux.to_point` on non-sided edges (`e != src.edge`),
/// avoiding repeated incoming-arc & turn scans for every sample point along the same edge.
struct EdgeDirectDir {
    w: f32,
    through: Vec<(f32, f32)>,
    arrivals: Vec<(f32, f32)>,
}

struct EdgeDirect {
    el: f32,
    backward: bool,
    dirs: [EdgeDirectDir; 2],
}

impl EdgeDirect {
    fn new(tree: &Tree, g: &Graph, m: &Metric, reader: &mut MetricReader<'_, '_>, e: u32) -> EdgeDirect {
        let via = m.has_via_bans().then(|| g.via_tables(m.is_car()));
        let he = g.hot_edge(e as usize);
        let el = he.len;
        let mut build = |node: u32, de: u32| -> EdgeDirectDir {
            let w = reader.weight_and_seconds(de).0;
            if !w.is_finite() {
                return EdgeDirectDir {
                    w: INF,
                    through: Vec::new(),
                    arrivals: Vec::new(),
                };
            }
            let mut through = Vec::with_capacity(2);
            if let Some(via) = via {
                for state in via.states::<true>(de) {
                    let (reached, len_s, _) = tree.state.get(state);
                    if reached.is_finite() {
                        through.push((reached, len_s));
                    }
                }
            } else {
                let (reached, len_s, _) = tree.state.get(de);
                if reached.is_finite() {
                    through.push((reached, len_s));
                }
            }
            let mut arrivals = Vec::with_capacity(4);
            for &out in g.out_arcs(node) {
                let arr_base = out ^ 1;
                if let Some(via) = via {
                    for state in via.states::<true>(arr_base) {
                        let arr = via.physical::<true>(state);
                        let (d, len_s, _) = tree.state.get(state);
                        if !d.is_finite() || via.next_state::<true>(state, de) == NONE {
                            continue;
                        }
                        let entry = d + m.turn(arr, de);
                        if entry.is_finite() {
                            arrivals.push((entry, len_s));
                        }
                    }
                } else {
                    let (d, len_s, _) = tree.state.get(arr_base);
                    if !d.is_finite() {
                        continue;
                    }
                    let entry = d + m.turn(arr_base, de);
                    if entry.is_finite() {
                        arrivals.push((entry, len_s));
                    }
                }
            }
            EdgeDirectDir { w, through, arrivals }
        };
        EdgeDirect {
            el,
            backward: false,
            dirs: [build(he.from, e * 2), build(he.to, e * 2 + 1)],
        }
    }

    fn new_backward(tree: &Tree, g: &Graph, m: &Metric, reader: &mut MetricReader<'_, '_>, e: u32) -> EdgeDirect {
        let via = m.has_via_bans().then(|| g.via_tables(m.is_car()));
        let he = g.hot_edge(e as usize);
        let el = he.len;
        let mut build = |head_node: u32, de: u32| -> EdgeDirectDir {
            let w = reader.weight_and_seconds(de).0;
            if !w.is_finite() {
                return EdgeDirectDir {
                    w: INF,
                    through: Vec::new(),
                    arrivals: Vec::new(),
                };
            }
            let mut through = Vec::with_capacity(1);
            let (reached, len_s, _) = tree.state.get(de);
            if reached.is_finite() {
                through.push((reached, len_s));
            }
            let mut departures = Vec::with_capacity(4);
            for &next in g.out_arcs(head_node) {
                let state = match via {
                    Some(via) => via.next_state::<true>(de, next),
                    None => next,
                };
                if state == NONE {
                    continue;
                }
                let (d, len_s, _) = tree.state.get(state);
                if !d.is_finite() {
                    continue;
                }
                let exit = m.turn(de, next) + d;
                if exit.is_finite() {
                    departures.push((exit, len_s));
                }
            }
            EdgeDirectDir {
                w,
                through,
                arrivals: departures,
            }
        };
        EdgeDirect {
            el,
            backward: true,
            dirs: [build(he.to, e * 2), build(he.from, e * 2 + 1)],
        }
    }

    /// Exact match for `Tree::to_point` (forward) or `Tree::from_point` (backward) returning `(cost, metres)`.
    #[inline]
    fn at(&self, frac: f64) -> Option<(f32, f32)> {
        let mut best: Option<(f32, f32)> = None;
        if self.backward {
            for (k, before) in [(0usize, frac), (1usize, 1.0 - frac)] {
                let dir = &self.dirs[k];
                if !dir.w.is_finite() {
                    continue;
                }
                let sub_w = portion(dir.w, before);
                for &(reached, len_s) in &dir.through {
                    let c = reached - sub_w;
                    if c.is_finite() && c >= 0.0 && best.is_none_or(|b| c < b.0) {
                        best = Some((c, (len_s - portion(self.el, before)).max(0.0)));
                    }
                }
                let share = 1.0 - before;
                let fwd_w = portion(dir.w, share);
                for &(exit, len_s) in &dir.arrivals {
                    let c = fwd_w + exit;
                    if c.is_finite() && best.is_none_or(|b| c < b.0) {
                        best = Some((c, portion(self.el, share) + len_s));
                    }
                }
            }
        } else {
            for (k, share) in [(0usize, frac), (1usize, 1.0 - frac)] {
                let dir = &self.dirs[k];
                if !dir.w.is_finite() {
                    continue;
                }
                let back_w = portion(dir.w, 1.0 - share);
                for &(reached, len_s) in &dir.through {
                    let c = reached - back_w;
                    if c.is_finite() && c >= 0.0 && best.is_none_or(|b| c < b.0) {
                        best = Some((c, (len_s - portion(self.el, 1.0 - share)).max(0.0)));
                    }
                }
                let fwd_w = portion(dir.w, share);
                for &(entry, len_s) in &dir.arrivals {
                    let c = entry + fwd_w;
                    if c.is_finite() && best.is_none_or(|b| c < b.0) {
                        best = Some((c, len_s + portion(self.el, share)));
                    }
                }
            }
        }
        best
    }
}

impl Tree {
    /// The bound's search (`timed_streets`): the earliest any route could
    /// enter each direction the last search didn't wholly settle, within
    /// `seconds`, together with the count of settled directions in time.
    /// Nothing when the search ran to its own bound.
    fn earliest_with(&self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, reuse: Option<Earliest>) -> Result<(usize, Earliest), SearchStopped> {
        let next = self.frontier;
        let (mut pages, mut heap) = match reuse {
            Some(e) => (e.pages, e.heap),
            None => (None, Oct::new()),
        };
        if self.finished() || !next.is_finite() {
            self.control.request_result()?;
            return Ok((
                0,
                Earliest {
                    pages,
                    heap,
                    active: false,
                    entered: 0,
                },
            ));
        }
        let earliest = pages.get_or_insert_with(|| Pages::new(g.n_edges() * 2, INF));
        earliest.ensure(g.n_edges() * 2);
        earliest.reset();
        heap.clear();
        let sided = m.sided();
        let car = m.is_car();
        let car_ends = self.active_car_ends();
        let via = (!sided && m.has_via_bans()).then(|| g.via_tables(car));
        let blocked = |de: u32| -> bool {
            if sided {
                sides::choices(g, de).iter().all(|&side| self.get(sides::id(g, de, side)) < next)
            } else if let Some(via) = via {
                if self.get(de) >= next {
                    return false;
                }
                via.states::<true>(de).all(|s| self.get(s) < next)
            } else {
                self.get(de) < next
            }
        };
        let mut reader = m.fast_reader();
        let backward = self.is_backward();
        let mut entered = 0usize;
        let mut settled_in_time = 0usize;
        for (i, (id, (c, _, t))) in self.reached().enumerate() {
            if i % 4096 == 0 {
                self.control.request_result()?;
            }
            if t > seconds {
                continue;
            }
            let is_settled = c < next;
            if is_settled {
                settled_in_time += 1;
            }
            // Settled directions in time, and the anchor's own when the search didn't settle them.
            let arc = if sided {
                sides::decode(g, id).0
            } else if let Some(via) = via {
                via.physical::<true>(id)
            } else {
                id
            };
            if is_settled || arc >> 1 == src.edge {
                let v = if backward { g.tail(arc) } else { g.head(arc) };
                for &oa in g.out_arcs(v) {
                    let o = if backward { oa ^ 1 } else { oa };
                    if !blocked(o) && (!car || car_ends.admits(g, o)) {
                        let prev = earliest.get(o);
                        if t < prev && reader.usable(o) {
                            if !prev.is_finite() {
                                entered += 1;
                            }
                            earliest.set(o, t);
                            heap.push(t, o);
                        }
                    }
                }
            }
        }
        let mut work = 0;
        let mut batch = self.control.batch();
        while let Some((t, de)) = heap.pop() {
            if t > earliest.get(de) {
                continue;
            }
            if let Some(reason) = batch.settle(work) {
                return Err(reason);
            }
            work += 1;
            let out = t + reader.seconds(de);
            if out <= seconds {
                let v = if backward { g.tail(de) } else { g.head(de) };
                for &oa in g.out_arcs(v) {
                    let o = if backward { oa ^ 1 } else { oa };
                    if !blocked(o) && (!car || car_ends.admits(g, o)) {
                        let prev = earliest.get(o);
                        if out < prev && reader.usable(o) {
                            if !prev.is_finite() {
                                entered += 1;
                            }
                            earliest.set(o, out);
                            heap.push(out, o);
                        }
                    }
                }
            }
        }
        Ok((
            settled_in_time,
            Earliest {
                pages,
                heap,
                active: true,
                entered,
            },
        ))
    }

    /// How much of what could be in time the last search left unsettled:
    /// directions the bound's search enters within `seconds`, against
    /// directions settled within them (none when it ran to its own bound).
    /// The isochrone widens its search while this is large and falling, so it
    /// shades on bounds as little as it can afford.
    pub fn unsettled_share(&self, g: &Graph, m: &Metric, src: &Snap, seconds: f32) -> Result<f64, SearchStopped> {
        self.unsettled_bound(g, m, src, seconds, None).map(|(share, _)| share)
    }

    /// `unsettled_share`, returning the `Earliest` bound table too so callers
    /// can reuse its pages across widening iterations and hand the final table
    /// directly to `timed_streets_with_hints`.
    pub fn unsettled_bound(&self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, reuse: Option<Earliest>) -> Result<(f64, Earliest), SearchStopped> {
        let (settled, earliest) = self.earliest_with(g, m, src, seconds, reuse)?;
        let share = if earliest.entered == 0 {
            0.0
        } else {
            earliest.entered as f64 / settled.max(1) as f64
        };
        Ok((share, earliest))
    }

    /// Visit every street the last forward search could put a traveller on
    /// within `seconds`, with points about every `step` metres along it, ends
    /// included. A point's time is what `to_point` gives (so what /v1/reach
    /// answers) when that's final; otherwise it's a lower bound on the time of
    /// the route there, so a place the route reaches in time never gets a
    /// time past `seconds`. Ferries are left out (their landings aren't).
    #[allow(clippy::too_many_arguments)]
    pub fn timed_streets(
        &self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        how: Sampling,
        cap: Option<CapCheck>,
        visit: impl FnMut(u32, &[Timed]),
        beside: impl FnMut(&[[f64; 2]]),
    ) -> Result<Sampled, SearchStopped> {
        self.timed_streets_with_hints(g, m, src, how, cap, TimedHints::default(), visit, beside)
    }

    /// `timed_streets_with_hints` appending directly into `points`, `runs`, and
    /// `beside`, splitting edge and `beside` sampling across up to `threads`
    /// worker threads when all auxiliary trees are already ready. Produces
    /// bit-for-bit identical output for any `threads >= 1`.
    #[allow(clippy::too_many_arguments)]
    pub fn timed_streets_into_parallel(
        &self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        how: Sampling,
        cap: Option<CapCheck>,
        hints: TimedHints,
        threads: usize,
        points: &mut Vec<([f64; 2], f32)>,
        runs: &mut Vec<std::ops::Range<usize>>,
        beside: &mut Vec<[f64; 2]>,
    ) -> Result<Sampled, SearchStopped> {
        let can_parallel = threads > 1 && hints.can_parallel(m, how, cap.is_some());
        if !can_parallel {
            return self.timed_streets_with_hints(
                g,
                m,
                src,
                how,
                cap,
                hints,
                |_, timed| {
                    runs.push(points.len()..points.len() + timed.len());
                    points.extend(timed.iter().map(|t| (t.point, t.time)));
                },
                |late| beside.extend_from_slice(late),
            );
        }

        let q = TimedQuery::new(self, g, m, src, how);
        let earliest = match hints.earliest {
            Some(e) => e,
            None => self.earliest_with(g, m, src, how.seconds, None)?.1,
        };
        let calm = m.p.detour_cap > 0.0 && cap.is_some();
        let mut out = Sampled::default();
        let fastest = if let Some(f) = hints.fastest {
            Some(f)
        } else {
            calm.then(|| {
                if q.backward {
                    Fastest::new_backward_with_ends(g, m, src, how.seconds, q.car_ends, &self.control)
                } else {
                    Fastest::new_with_ends(g, m, src, how.seconds, q.car_ends, &self.control)
                }
            })
        };
        if let Some(reason) = fastest.as_ref().and_then(|f| f.stopped) {
            return Err(reason);
        }
        out.work[0] += fastest.as_ref().map_or(0, |f| f.settled);

        let (edges, others) = self.collect_edges_and_others(&q, &earliest, fastest.as_ref());
        let Some([x_lo, x_hi, y_lo, y_hi]) = beside_bounds(g, &edges, how.margin) else {
            out.settled = out.work.iter().sum();
            return Ok(out);
        };

        let cap_ref: Option<(&Metric, &Tree)> = match &cap {
            Some(c) if calm => Some((c.direct, &*c.tree)),
            _ => None,
        };
        let fastest_ref = fastest.as_ref();
        let earliest_ref = &earliest;
        let edges_ref = &edges;
        let others_ref = &others;

        struct ChunkOut {
            points: Vec<([f64; 2], f32)>,
            runs: Vec<std::ops::Range<usize>>,
            beside: Vec<[f64; 2]>,
            bounded: usize,
            fastest: usize,
            unsettled: usize,
            direct_used: bool,
        }

        let run_chunk = |e_slice: &[u32], o_slice: &[u32]| -> Result<ChunkOut, SearchStopped> {
            let mut sampler = EdgeSampler::new(
                self,
                q,
                earliest_ref,
                fastest_ref.map_or(FastestSource::None, FastestSource::Fixed),
                match cap_ref {
                    Some((direct, tree)) => CapState::Ready { direct, tree, used: false },
                    None => CapState::Off,
                },
            );
            let mut chunk_points: Vec<([f64; 2], f32)> = Vec::with_capacity(e_slice.len() * 5);
            let mut chunk_runs: Vec<std::ops::Range<usize>> = Vec::with_capacity(e_slice.len());
            let mut chunk_beside: Vec<[f64; 2]> = Vec::new();

            for &e in e_slice {
                let run_start = chunk_points.len();
                if sampler.sample_edge(e, |t| chunk_points.push((t.point, t.time)))? {
                    chunk_runs.push(run_start..chunk_points.len());
                }
            }
            sample_beside_slice(&q, edges_ref, o_slice, [x_lo, x_hi, y_lo, y_hi], &mut sampler.space, &self.control, |pts| {
                chunk_beside.extend_from_slice(pts);
            })?;

            Ok(ChunkOut {
                points: chunk_points,
                runs: chunk_runs,
                beside: chunk_beside,
                bounded: sampler.bounded,
                fastest: sampler.fastest_cnt,
                unsettled: sampler.unsettled,
                direct_used: sampler.cap.was_used(),
            })
        };

        let n_workers = threads.min(edges.len().div_ceil(1024).max(1));
        let e_chunk = edges.len().div_ceil(n_workers);
        let o_chunk = others.len().div_ceil(n_workers).max(1);
        let results: Vec<Result<ChunkOut, SearchStopped>> = if n_workers <= 1 {
            vec![run_chunk(&edges, &others)]
        } else {
            let slice_for = |t: usize| {
                let e0 = (t * e_chunk).min(edges_ref.len());
                let e1 = ((t + 1) * e_chunk).min(edges_ref.len());
                let o0 = (t * o_chunk).min(others_ref.len());
                let o1 = ((t + 1) * o_chunk).min(others_ref.len());
                (&edges_ref[e0..e1], &others_ref[o0..o1])
            };
            std::thread::scope(|s| {
                let handles: Vec<_> = (1..n_workers)
                    .map(|t| {
                        let (es, os) = slice_for(t);
                        s.spawn(move || run_chunk(es, os))
                    })
                    .collect();
                let mut out = Vec::with_capacity(n_workers);
                let (es0, os0) = slice_for(0);
                out.push(run_chunk(es0, os0));
                for h in handles {
                    match h.join() {
                        Ok(r) => out.push(r),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                out
            })
        };

        let mut direct_used = false;
        let total_new_pts: usize = results.iter().filter_map(|r| r.as_ref().ok()).map(|c| c.points.len()).sum();
        let total_new_runs: usize = results.iter().filter_map(|r| r.as_ref().ok()).map(|c| c.runs.len()).sum();
        let total_new_beside: usize = results.iter().filter_map(|r| r.as_ref().ok()).map(|c| c.beside.len()).sum();
        points.reserve(total_new_pts);
        runs.reserve(total_new_runs);
        beside.reserve(total_new_beside);
        for res in results {
            let chunk = res?;
            let base = points.len();
            points.extend_from_slice(&chunk.points);
            runs.extend(chunk.runs.into_iter().map(|r| (r.start + base)..(r.end + base)));
            beside.extend_from_slice(&chunk.beside);
            out.bounded += chunk.bounded;
            out.fastest += chunk.fastest;
            out.unsettled += chunk.unsettled;
            direct_used |= chunk.direct_used;
        }
        if direct_used && let Some(c) = cap.as_ref() {
            c.tree.result()?;
            out.work[1] += c.tree.settled;
        }
        out.settled = out.work.iter().sum();
        Ok(out)
    }

    /// `timed_streets`, reusing any precomputed `earliest`, `fastest`, or
    /// `direct` cap-check tree supplied in `hints`.
    #[allow(clippy::too_many_arguments)]
    pub fn timed_streets_with_hints(
        &self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        how: Sampling,
        cap: Option<CapCheck>,
        hints: TimedHints,
        visit: impl FnMut(u32, &[Timed]),
        beside: impl FnMut(&[[f64; 2]]),
    ) -> Result<Sampled, SearchStopped> {
        self.timed_streets_query(TimedQuery::new(self, g, m, src, how), cap, hints, visit, beside)
    }

    fn timed_streets_query(
        &self,
        q: TimedQuery<'_, '_>,
        cap: Option<CapCheck<'_, '_>>,
        hints: TimedHints,
        mut visit: impl FnMut(u32, &[Timed]),
        beside: impl FnMut(&[[f64; 2]]),
    ) -> Result<Sampled, SearchStopped> {
        let earliest = match hints.earliest {
            Some(e) => e,
            None => self.earliest_with(q.g, q.m, q.src, q.how.seconds, None)?.1,
        };
        let mut out = Sampled::default();
        // Where another route than the tree's could be quicker: Calm's cap,
        // and trips long enough in a straight line for a weighted search.
        let calm = q.m.p.detour_cap > 0.0 && cap.is_some();
        let fastest_init = if let Some(f) = hints.fastest {
            Some(f)
        } else {
            calm.then(|| {
                if q.backward {
                    Fastest::new_backward_with_ends(q.g, q.m, q.src, q.how.seconds, q.car_ends, &self.control)
                } else {
                    Fastest::new_with_ends(q.g, q.m, q.src, q.how.seconds, q.car_ends, &self.control)
                }
            })
        };
        if let Some(reason) = fastest_init.as_ref().and_then(|f| f.stopped) {
            return Err(reason);
        }
        out.work[0] += fastest_init.as_ref().map_or(0, |f| f.settled);

        let (edges, others) = self.collect_edges_and_others(&q, &earliest, fastest_init.as_ref());
        let cap_state = match cap {
            Some(cap) if calm => CapState::Lazy {
                cap,
                searched: hints.direct_searched,
                accounted: false,
                work: 0,
            },
            _ => CapState::Off,
        };
        let mut sampler = EdgeSampler::new(self, q, &earliest, FastestSource::Lazy { slot: fastest_init, work: 0 }, cap_state);
        let mut timed: Vec<Timed> = Vec::new();
        for &e in &edges {
            timed.clear();
            if sampler.sample_edge(e, |t| timed.push(t))? {
                visit(e, &timed);
            }
        }
        out.bounded = sampler.bounded;
        out.fastest = sampler.fastest_cnt;
        out.unsettled = sampler.unsettled;
        out.work[0] += sampler.fastest.settled_work();
        out.work[1] += sampler.cap.settled_work();

        // The streets beside those: reached, but with no way onto them in time.
        let Some(bbox) = beside_bounds(q.g, &edges, q.how.margin) else {
            out.settled = out.work.iter().sum();
            return Ok(out);
        };
        sample_beside_slice(&q, &edges, &others, bbox, &mut sampler.space, &self.control, beside)?;
        out.settled = out.work.iter().sum();
        Ok(out)
    }

    /// Single-pass collection of sorted, deduplicated in-time `edges` (merged
    /// in O(N) with `earliest` and `fastest`) and late `others` from `self`.
    fn collect_edges_and_others(&self, q: &TimedQuery<'_, '_>, earliest: &Earliest, fastest: Option<&Fastest>) -> (Vec<u32>, Vec<u32>) {
        let (g, m, src, seconds) = (q.g, q.m, q.src, q.how.seconds);
        let mut reader = m.fast_reader();
        let mut edges: Vec<u32> = Vec::new();
        let mut others: Vec<u32> = Vec::new();
        let mut edges_sorted = true;
        let mut last_edge = 0u32;
        let mut others_sorted = true;
        let mut last_other = 0u32;
        for (id, (_, _, t)) in self.reached() {
            let de = if q.sided {
                sides::decode(g, id).0
            } else if let Some(via) = q.via {
                via.physical::<true>(id)
            } else {
                id
            };
            let e = de >> 1;
            if t <= seconds || e == src.edge || t - reader.seconds(de) <= seconds {
                if edges.is_empty() {
                    edges.push(e);
                    last_edge = e;
                } else if e != last_edge {
                    if e < last_edge {
                        edges_sorted = false;
                    }
                    edges.push(e);
                    last_edge = e;
                }
            } else if others.is_empty() {
                others.push(e);
                last_other = e;
            } else if e != last_other {
                if e < last_other {
                    others_sorted = false;
                }
                others.push(e);
                last_other = e;
            }
        }
        if !edges_sorted {
            edges.sort_unstable();
            edges.dedup();
        }
        if !others_sorted {
            others.sort_unstable();
            others.dedup();
        }
        // `Pages::written()` iterates pages in ascending id order, so `earliest`
        // and `fastest` edge streams are already non-decreasing and merge in O(N).
        if earliest.active || fastest.is_some() {
            let mut extra: Vec<u32> = Vec::new();
            let mut prev = u32::MAX;
            for de in earliest.reached() {
                let e = de >> 1;
                if e != prev {
                    extra.push(e);
                    prev = e;
                }
            }
            let early_end = extra.len();
            prev = u32::MAX;
            if let Some(f) = fastest {
                for de in f.reached() {
                    let e = de >> 1;
                    if e != prev {
                        extra.push(e);
                        prev = e;
                    }
                }
            }
            let (e_part, f_part) = extra.split_at(early_end);
            let mut merged = Vec::with_capacity(edges.len() + extra.len() / 2);
            let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
            while i < edges.len() || j < e_part.len() || k < f_part.len() {
                let a = edges.get(i).copied().unwrap_or(u32::MAX);
                let b = e_part.get(j).copied().unwrap_or(u32::MAX);
                let c = f_part.get(k).copied().unwrap_or(u32::MAX);
                let m_val = a.min(b).min(c);
                merged.push(m_val);
                if a == m_val {
                    i += 1;
                }
                if b == m_val {
                    j += 1;
                }
                if c == m_val {
                    k += 1;
                }
            }
            edges = merged;
        }
        (edges, others)
    }
}

#[derive(Clone, Copy)]
struct TimedQuery<'a, 'g> {
    g: &'a Graph,
    m: &'a Metric<'g>,
    src: &'a Snap,
    how: Sampling,
    sided: bool,
    backward: bool,
    car_ends: Option<&'a crate::car::Ends>,
    via: Option<crate::via_bans::ViaTables<'a>>,
}

impl<'a, 'g> TimedQuery<'a, 'g> {
    fn new(tree: &'a Tree, g: &'a Graph, m: &'a Metric<'g>, src: &'a Snap, how: Sampling) -> Self {
        let sided = m.sided();
        let backward = tree.is_backward();
        let car = m.is_car();
        let car_ends = car.then(|| tree.active_car_ends());
        let via = (!sided && m.has_via_bans()).then(|| g.via_tables(car));
        Self {
            g,
            m,
            src,
            how,
            sided,
            backward,
            car_ends,
            via,
        }
    }
}

enum FastestSource<'a> {
    None,
    Fixed(&'a Fastest),
    Lazy { slot: Option<Fastest>, work: usize },
}

impl FastestSource<'_> {
    fn as_ref(&self) -> Option<&Fastest> {
        match self {
            Self::None => None,
            Self::Fixed(f) => Some(f),
            Self::Lazy { slot, .. } => slot.as_ref(),
        }
    }

    fn get(&mut self, q: &TimedQuery<'_, '_>, control: &SearchControl) -> Result<Option<&Fastest>, SearchStopped> {
        match self {
            Self::None => Ok(None),
            Self::Fixed(f) => Ok(Some(f)),
            Self::Lazy { slot, work } => {
                if slot.is_none() {
                    let f = if q.backward {
                        Fastest::new_backward_with_ends(q.g, q.m, q.src, q.how.seconds, q.car_ends, control)
                    } else {
                        Fastest::new_with_ends(q.g, q.m, q.src, q.how.seconds, q.car_ends, control)
                    };
                    *work += f.settled;
                    if let Some(reason) = f.stopped {
                        return Err(reason);
                    }
                    *slot = Some(f);
                }
                Ok(slot.as_ref())
            }
        }
    }

    fn settled_work(&self) -> usize {
        match self {
            Self::Lazy { work, .. } => *work,
            _ => 0,
        }
    }
}

enum CapState<'c, 'g> {
    Off,
    Lazy {
        cap: CapCheck<'c, 'g>,
        searched: bool,
        accounted: bool,
        work: usize,
    },
    Ready {
        direct: &'c Metric<'g>,
        tree: &'c Tree,
        used: bool,
    },
}

impl<'c, 'g> CapState<'c, 'g> {
    fn is_active(&self) -> bool {
        !matches!(self, Self::Off)
    }

    fn direct_metres(
        &mut self,
        q: &TimedQuery<'_, '_>,
        here: Snap,
        edge_direct: &mut Option<EdgeDirect>,
        direct_reader: &mut Option<MetricReader<'c, 'g>>,
    ) -> f64 {
        let (dm, dtree): (&'c Metric<'g>, &Tree) = match self {
            Self::Off => return 0.0,
            Self::Lazy {
                cap,
                searched,
                accounted,
                work,
            } => {
                if !*searched {
                    *searched = true;
                    if q.backward {
                        cap.tree.backward_time_capped(q.g, cap.direct, q.src, q.how.seconds, cap.factor, cap.budget);
                    } else {
                        cap.tree.forward_time_capped(q.g, cap.direct, q.src, q.how.seconds, cap.factor, cap.budget);
                    }
                }
                if !*accounted {
                    *accounted = true;
                    *work += cap.tree.settled;
                }
                (cap.direct, &*cap.tree)
            }
            Self::Ready { direct, tree, used } => {
                *used = true;
                (*direct, *tree)
            }
        };
        if dtree.result().is_ok() {
            let found = if here.edge == q.src.edge || dm.sided() {
                if q.backward {
                    dtree.from_point(q.g, dm, &here).map(|(cost, d, _)| (cost, d))
                } else {
                    dtree.to_point(q.g, dm, &here).map(|(cost, d, _)| (cost, d))
                }
            } else {
                let ed = edge_direct.get_or_insert_with(|| {
                    let dr = direct_reader.get_or_insert_with(|| dm.fast_reader());
                    if q.backward {
                        EdgeDirect::new_backward(dtree, q.g, dm, dr, here.edge)
                    } else {
                        EdgeDirect::new(dtree, q.g, dm, dr, here.edge)
                    }
                });
                ed.at(here.frac)
            };
            found.filter(|&(cost, _)| cost < dtree.frontier()).map_or(0.0, |(_, d)| f64::from(d))
        } else {
            0.0
        }
    }

    fn check_result(&self) -> Result<(), SearchStopped> {
        match self {
            Self::Lazy { cap, accounted: true, .. } => cap.tree.result(),
            Self::Ready { tree, used: true, .. } => tree.result(),
            _ => Ok(()),
        }
    }

    fn was_used(&self) -> bool {
        match self {
            Self::Lazy { accounted, .. } => *accounted,
            Self::Ready { used, .. } => *used,
            Self::Off => false,
        }
    }

    fn settled_work(&self) -> usize {
        match self {
            Self::Lazy { work, .. } => *work,
            _ => 0,
        }
    }
}

struct EdgeSampler<'a, 'c, 'g> {
    tree: &'a Tree,
    q: TimedQuery<'a, 'g>,
    earliest: &'a Earliest,
    fastest: FastestSource<'a>,
    cap: CapState<'c, 'g>,
    next: f32,
    below: f32,
    finished: bool,
    long: bool,
    cos_src: f64,
    reader: MetricReader<'a, 'g>,
    direct_reader: Option<MetricReader<'c, 'g>>,
    entries: Vec<(u32, f32, f32, f32, f32, bool, f32)>,
    samples: Vec<(f64, [f64; 2], u32)>,
    space: Along,
    bounded: usize,
    fastest_cnt: usize,
    unsettled: usize,
}

impl<'a, 'c, 'g> EdgeSampler<'a, 'c, 'g> {
    fn new(tree: &'a Tree, q: TimedQuery<'a, 'g>, earliest: &'a Earliest, fastest: FastestSource<'a>, cap: CapState<'c, 'g>) -> Self {
        let next = tree.frontier;
        let long = q.m.p.long_leg_weight > 1.0 && q.how.top_speed * f64::from(q.how.seconds) >= f64::from(q.m.p.long_leg_m);
        Self {
            tree,
            q,
            earliest,
            fastest,
            cap,
            next,
            below: next - next.abs() * 1e-6,
            finished: tree.finished(),
            long,
            cos_src: q.src.point[1].to_radians().cos(),
            reader: q.m.fast_reader(),
            direct_reader: None,
            entries: Vec::new(),
            samples: Vec::new(),
            space: Along::default(),
            bounded: 0,
            fastest_cnt: 0,
            unsettled: 0,
        }
    }

    fn sample_edge(&mut self, e: u32, mut on_point: impl FnMut(Timed)) -> Result<bool, SearchStopped> {
        let q = self.q;
        let (g, m, src) = (q.g, q.m, q.src);
        let Sampling { seconds, step, top_speed, .. } = q.how;
        let calm = self.cap.is_active();
        let next = self.next;
        let below = self.below;
        self.tree.control.request_result()?;
        if g.way_has_flag_of(e * 2, crate::graph::W_FERRY) {
            return Ok(false);
        }
        let el = g.edge_len(e as usize);
        let (w_fwd, secs_fwd) = self.reader.weight_and_seconds(e * 2);
        let (w_bwd, secs_bwd) = self.reader.weight_and_seconds(e * 2 + 1);
        let usable_fwd = w_fwd.is_finite() && q.car_ends.is_none_or(|ends| ends.admits(g, e * 2));
        let usable_bwd = w_bwd.is_finite() && q.car_ends.is_none_or(|ends| ends.admits(g, e * 2 + 1));
        self.entries.clear();
        for (de, w, secs, usable) in [(e * 2, w_fwd, secs_fwd, usable_fwd), (e * 2 + 1, w_bwd, secs_bwd, usable_bwd)] {
            if !usable {
                continue;
            }
            if q.sided {
                for &side in sides::choices(g, de) {
                    let s = sides::id(g, de, side);
                    let sw = w * sides::factor(m, de, side);
                    let (c, l, t) = self.tree.state.get(s);
                    self.entries.push((de, c - sw, t - secs, sw, secs, c < next, l - el));
                }
            } else if q.backward {
                // Trips starting on `e` always start in base state `de` (even with via-bans).
                let (c, l, t) = self.tree.state.get(de);
                self.entries.push((de, c - w, t - secs, w, secs, c < next, l - el));
            } else if let Some(via) = q.via {
                for s in via.states::<true>(de) {
                    let (c, l, t) = self.tree.state.get(s);
                    self.entries.push((de, c - w, t - secs, w, secs, c < next, l - el));
                }
            } else {
                let (c, l, t) = self.tree.state.get(de);
                self.entries.push((de, c - w, t - secs, w, secs, c < next, l - el));
            }
        }
        let e_fwd = if self.finished { INF } else { self.earliest.get(e * 2) };
        let e_bwd = if self.finished { INF } else { self.earliest.get(e * 2 + 1) };
        let mut f_entries = self.fastest.as_ref().map(|f| (f.entry.get(e * 2), f.entry.get(e * 2 + 1)));
        let total_len = along(g, e, step, &mut self.samples, &mut self.space, &self.tree.control)?;
        let span = total_len.max(f64::from(el)) + 1.0;
        let from_pt = self.samples.first().map_or_else(|| g.coord(g.edge_from(e as usize)), |s| s.1);
        let edge_maybe_long = self.long && line_at_most(src.point, from_pt, self.cos_src) + span >= f64::from(m.p.long_leg_m);
        let mut edge_dist: Option<(f64, f64)> = None;
        let mut edge_direct: Option<EdgeDirect> = None;

        for (i, &(frac, point, seg)) in self.samples.iter().enumerate() {
            if i % 4096 == 0 {
                self.tree.control.request_result()?;
            }
            let share = |de: u32| {
                if q.backward {
                    if de & 1 == 0 { 1.0 - frac } else { frac }
                } else if de & 1 == 0 {
                    frac
                } else {
                    1.0 - frac
                }
            };
            let (mut time, mut exact, metres) = if e == src.edge {
                let here = Snap {
                    edge: e,
                    frac,
                    point,
                    seg,
                    dist_m: 0.0,
                    original: None,
                    dir: None,
                };
                let hit = if q.backward {
                    self.tree.from_point(g, m, &here)
                } else {
                    self.tree.to_point(g, m, &here)
                };
                match hit.filter(|&(c, _, _)| c < next) {
                    Some((_, d, t)) => (t, true, d),
                    None if self.finished => (INF, false, INF),
                    None => ((haversine(src.point, point) / top_speed) as f32, false, INF),
                }
            } else {
                let mut best: Option<(f32, f32, f32)> = None;
                for &(de, entry, at, w, secs, _, len) in &self.entries {
                    if entry.is_finite() {
                        let sh = share(de);
                        let x = (entry + portion(w, sh), at + portion(secs, sh), len + portion(el, sh));
                        if best.is_none_or(|b| x.0 < b.0) {
                            best = Some(x);
                        }
                    }
                }
                let final_answer = best.filter(|&(cost, _, _)| {
                    cost < next
                        || self
                            .entries
                            .iter()
                            .all(|&(de, entry, _, w, _, _, _)| (entry.is_finite() && entry < below) || next + portion(w, share(de)) > cost)
                });
                match final_answer {
                    Some((_, t, d)) => (t.max(0.0), true, d.max(0.0)),
                    None if self.finished => (INF, false, INF),
                    None => {
                        let mut bound = INF;
                        if usable_fwd {
                            let along_s = portion(secs_fwd, if q.backward { 1.0 - frac } else { frac });
                            for x in self.entries.iter().filter(|x| x.0 == e * 2 && x.5) {
                                bound = bound.min(x.2 + along_s);
                            }
                            if e_fwd.is_finite() {
                                bound = bound.min(e_fwd + along_s);
                            }
                        }
                        if usable_bwd {
                            let along_s = portion(secs_bwd, if q.backward { frac } else { 1.0 - frac });
                            for x in self.entries.iter().filter(|x| x.0 == e * 2 + 1 && x.5) {
                                bound = bound.min(x.2 + along_s);
                            }
                            if e_bwd.is_finite() {
                                bound = bound.min(e_bwd + along_s);
                            }
                        }
                        (bound.max(0.0), false, INF)
                    }
                }
            };
            let long_trip = if edge_maybe_long {
                let (d_lo, d_hi) = *edge_dist.get_or_insert_with(|| {
                    let d0 = haversine(src.point, from_pt);
                    ((d0 - span).max(0.0), d0 + span)
                });
                let thr = f64::from(m.p.long_leg_m);
                if d_hi < thr {
                    false
                } else if d_lo >= thr {
                    true
                } else {
                    haversine(src.point, point) >= thr
                }
            } else {
                false
            };
            if time <= seconds && !exact {
                self.bounded += 1;
            }
            let settled_answer = exact;
            if (calm || long_trip)
                && let Some(f) = self.fastest.get(&q, &self.tree.control)?
            {
                let (f_fwd, f_bwd) = *f_entries.get_or_insert_with(|| (f.entry.get(e * 2), f.entry.get(e * 2 + 1)));
                let dirs = [
                    EdgeDirTiming {
                        usable: usable_fwd,
                        secs: secs_fwd,
                        entry: f_fwd,
                    },
                    EdgeDirTiming {
                        usable: usable_bwd,
                        secs: secs_bwd,
                        entry: f_bwd,
                    },
                ];
                let quick = f.at_edge(e, frac, dirs);
                if quick <= seconds && quick < time {
                    let other = if long_trip {
                        true
                    } else if !calm {
                        false
                    } else if !exact {
                        true
                    } else {
                        let m_f64 = f64::from(metres);
                        let (d_lo, d_hi) = *edge_dist.get_or_insert_with(|| {
                            let d0 = haversine(src.point, from_pt);
                            ((d0 - span).max(0.0), d0 + span)
                        });
                        let stands_straight = if m_f64 <= crate::plan::detour_limit(&m.p, d_lo) {
                            true
                        } else if m_f64 > crate::plan::detour_limit(&m.p, d_hi) {
                            false
                        } else {
                            m_f64 <= crate::plan::detour_limit(&m.p, haversine(src.point, point))
                        };
                        if stands_straight {
                            false
                        } else {
                            let here = Snap {
                                edge: e,
                                frac,
                                point,
                                seg,
                                dist_m: 0.0,
                                original: None,
                                dir: None,
                            };
                            let direct_m = self.cap.direct_metres(&q, here, &mut edge_direct, &mut self.direct_reader);
                            m_f64 > crate::plan::detour_limit(&m.p, direct_m)
                        }
                    };
                    if other {
                        time = quick;
                        exact = false;
                        self.fastest_cnt += 1;
                        self.unsettled += usize::from(!settled_answer);
                    }
                }
            }
            self.cap.check_result()?;
            on_point(Timed { frac, point, time, exact });
        }
        Ok(true)
    }
}

fn beside_bounds(g: &Graph, edges: &[u32], margin: f64) -> Option<[f64; 4]> {
    let lo = edges
        .iter()
        .map(|&e| g.coord(g.edge_from(e as usize)))
        .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1])])?;
    let hi = edges
        .iter()
        .map(|&e| g.coord(g.edge_from(e as usize)))
        .fold(lo, |a, b| [a[0].max(b[0]), a[1].max(b[1])]);
    let (dy, dx) = (margin / 111_195.0, margin / (111_195.0 * lo[1].to_radians().cos().max(0.01)));
    Some([lo[0] - dx, hi[0] + dx, lo[1] - dy, hi[1] + dy])
}

fn sample_beside_slice(
    q: &TimedQuery<'_, '_>,
    edges: &[u32],
    o_slice: &[u32],
    bbox: [f64; 4],
    space: &mut Along,
    control: &SearchControl,
    mut emit: impl FnMut(&[[f64; 2]]),
) -> Result<(), SearchStopped> {
    if o_slice.is_empty() {
        return Ok(());
    }
    let [x_lo, x_hi, y_lo, y_hi] = bbox;
    let near = |p: [f64; 2]| p[0] >= x_lo && p[0] <= x_hi && p[1] >= y_lo && p[1] <= y_hi;
    let mut pts_buf = Vec::new();
    let mut ei = edges.partition_point(|&x| x < o_slice[0]);
    for &e in o_slice {
        control.request_result()?;
        while ei < edges.len() && edges[ei] < e {
            ei += 1;
        }
        if ei < edges.len() && edges[ei] == e {
            continue;
        }
        if q.g.way_has_flag_of(e * 2, crate::graph::W_FERRY) {
            continue;
        }
        if !near(q.g.coord(q.g.edge_from(e as usize))) && !near(q.g.coord(q.g.edge_to(e as usize))) {
            continue;
        }
        along_points(q.g, e, q.how.step, &mut pts_buf, space, control)?;
        emit(&pts_buf);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::graph::{FOOT_FWD, W_BIKE_FWD};
    use crate::test_support::Network;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn along_two_point_matches_multi_segment_and_reverse_oneway_start() {
        let cases = [
            ([-902_000_000, 386_000_000], [-902_000_000, 386_004_498], 12.5),
            ([-902_000_000, 386_000_000], [-902_000_000, 386_001_800], 5.0),
        ];
        let control = SearchControl::default();
        for (p0, p1, step) in cases {
            let mut n2 = Network::new(&[p0, p1]);
            // Reverse-only one-way street: forward unusable, backward usable.
            let e2 = n2.edge(0, 1);
            e2.way.flags &= !W_BIKE_FWD;
            e2.way.foot &= !FOOT_FWD;
            let g2 = n2.build();

            let mut n3 = Network::new(&[p0, p1]);
            let e3 = n3.edge(0, 1);
            e3.way.flags &= !W_BIKE_FWD;
            e3.way.foot &= !FOOT_FWD;
            e3.shape = vec![p0, p0, p1];
            let g3 = n3.build();

            let (mut out2, mut out3) = (Vec::new(), Vec::new());
            let (mut sp2, mut sp3) = (Along::default(), Along::default());
            let len2 = along(&g2, 0, step, &mut out2, &mut sp2, &control).unwrap();
            let len3 = along(&g3, 0, step, &mut out3, &mut sp3, &control).unwrap();
            assert_eq!(len2.to_bits(), len3.to_bits());
            assert_eq!(out2.len(), out3.len());
            for (a, b) in out2.iter().zip(&out3) {
                assert!((0.0..=1.0).contains(&a.0), "frac out of range: {}", a.0);
                assert_eq!(a.0.to_bits(), b.0.to_bits(), "frac mismatch");
                assert_eq!(a.1[0].to_bits(), b.1[0].to_bits(), "lon mismatch");
                assert_eq!(a.1[1].to_bits(), b.1[1].to_bits(), "lat mismatch");
            }
            let last_frac = out2.last().unwrap().0;
            assert_eq!(last_frac, 1.0);

            let (mut pts2, mut pts3) = (Vec::new(), Vec::new());
            along_points(&g2, 0, step, &mut pts2, &mut sp2, &control).unwrap();
            along_points(&g3, 0, step, &mut pts3, &mut sp3, &control).unwrap();
            assert_eq!(pts2.len(), pts3.len());
            for (a, b) in pts2.iter().zip(&pts3) {
                assert_eq!(a[0].to_bits(), b[0].to_bits());
                assert_eq!(a[1].to_bits(), b[1].to_bits());
            }

            // Start at `src.frac == 1.0` on the reverse-only one-way stretch: the last sample
            // (`k == n`, `frac == 1.0`) is the start point itself and must time to 0.0 s.
            let m = Metric::lazy(&g2, Params::builtin("safer", None).unwrap());
            let src = Snap {
                edge: 0,
                frac: 1.0,
                point: [to_deg(p1[0]), to_deg(p1[1])],
                seg: 0,
                dist_m: 0.0,
                original: None,
                dir: None,
            };
            let fastest = Fastest::new(&g2, &m, &src, 600.0, &control);
            assert!(!m.usable(0));
            assert!(m.usable(1));
            let t = fastest.at_edge(
                0,
                last_frac,
                [
                    EdgeDirTiming {
                        usable: false,
                        secs: INF,
                        entry: INF,
                    },
                    EdgeDirTiming {
                        usable: true,
                        secs: m.seconds(1),
                        entry: INF,
                    },
                ],
            );
            assert_eq!(t, 0.0);
        }
    }

    #[test]
    fn unsettled_bound_reuses_earliest_across_growing_graphs() {
        let grid = |side: usize| {
            let mut nodes = Vec::with_capacity(side * side);
            for y in 0..side {
                for x in 0..side {
                    nodes.push([-902_000_000 + (x as i32) * 500, 386_000_000 + (y as i32) * 500]);
                }
            }
            let mut net = Network::new(&nodes);
            for y in 0..side {
                for x in 0..side {
                    let u = (y * side + x) as u32;
                    if x + 1 < side {
                        net.edge(u, u + 1);
                    }
                    if y + 1 < side {
                        net.edge(u, u + side as u32);
                    }
                }
            }
            net.build()
        };
        let snap_edge = |g: &Graph, edge: u32| Snap {
            edge,
            frac: 0.5,
            point: g.coord(g.edge_from(edge as usize)),
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };

        // Small graph: 1 page of `Pages<f32>` (`n_edges * 2 < 4096`).
        let g_small = grid(4);
        assert!(g_small.n_edges() * 2 < 4096);
        let m_small = Metric::lazy(&g_small, Params::builtin("safer", None).unwrap());
        let src_small = snap_edge(&g_small, 0);
        let mut fwd_small = Tree::new(&g_small);
        fwd_small.forward_time_capped(&g_small, &m_small, &src_small, 600.0, 1.5, 2);
        assert!(!fwd_small.finished());
        let (_, earliest_small) = fwd_small.unsettled_bound(&g_small, &m_small, &src_small, 600.0, None).unwrap();

        // Larger graph: > 4096 directed edges (needs page index >= 1).
        let g_large = grid(36);
        assert!(g_large.n_edges() * 2 > 4096);
        let m_large = Metric::lazy(&g_large, Params::builtin("safer", None).unwrap());
        let high_edge = (g_large.n_edges() - 1) as u32;
        assert!(high_edge * 2 >= 4096);
        let src_large = snap_edge(&g_large, high_edge);
        let mut fwd_large = Tree::new(&g_large);
        fwd_large.forward_time_capped(&g_large, &m_large, &src_large, 600.0, 1.5, 4);
        assert!(!fwd_large.finished());

        let (share_fresh, fresh) = fwd_large.unsettled_bound(&g_large, &m_large, &src_large, 600.0, None).unwrap();
        let (share_reused, reused) = fwd_large.unsettled_bound(&g_large, &m_large, &src_large, 600.0, Some(earliest_small)).unwrap();
        assert_eq!(share_reused.to_bits(), share_fresh.to_bits());
        assert_eq!(reused.entered, fresh.entered);
        assert!(reused.entered > 0);
    }

    #[test]
    fn timed_hints_can_parallel_and_search_control_with_abort() {
        let mut net = Network::new(&[[-902_000_000, 386_000_000], [-902_000_000, 386_010_000], [-901_990_000, 386_010_000]]);
        net.edge(0, 1);
        net.edge(1, 2);
        let g = net.build();
        let safer = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
        let direct = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let src = Snap {
            edge: 0,
            frac: 0.5,
            point: [-90.2, 38.6005],
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };
        let short_how = Sampling {
            seconds: 60.0,
            step: 12.5,
            top_speed: 6.0,
            margin: 100.0,
        };
        let long_how = Sampling {
            seconds: 3600.0,
            step: 12.5,
            top_speed: 8.0,
            margin: 100.0,
        };

        let empty = TimedHints::default();
        assert!(!empty.can_parallel(&safer, short_how, true), "calm without direct_searched");
        assert!(empty.can_parallel(&direct, short_how, false), "non-calm short");
        assert!(!empty.can_parallel(&direct, long_how, false), "long without fastest");

        let f = Fastest::new(&g, &direct, &src, 60.0, &SearchControl::default());
        let ready_long = TimedHints {
            fastest: Some(f),
            ..TimedHints::default()
        };
        assert!(ready_long.can_parallel(&direct, long_how, false));
        let ready_calm = TimedHints {
            direct_searched: true,
            ..TimedHints::default()
        };
        assert!(ready_calm.can_parallel(&safer, short_how, true));

        // `with_abort` stops `Fastest` and `Tree` without mutating caller's `cancelled`,
        // while still honoring caller cancellation.
        let parent = SearchControl::request();
        let abort = Arc::new(AtomicBool::new(false));
        let child = parent.with_abort(abort.clone());
        assert!(!child.is_cancelled());

        abort.store(true, Ordering::Relaxed);
        assert!(child.is_cancelled());
        assert!(!parent.cancelled.load(Ordering::Relaxed));
        assert!(!parent.is_cancelled());
        let stopped_fast = Fastest::new(&g, &safer, &src, 600.0, &child);
        assert_eq!(stopped_fast.stopped, Some(SearchStopped::Cancelled));
        assert_eq!(stopped_fast.settled, 0);
        let mut t = Tree::new(&g);
        t.control = child;
        t.forward_time_capped(&g, &direct, &src, 600.0, 1.5, 100);
        assert_eq!(t.result(), Err(SearchStopped::Cancelled));
        assert_eq!(t.settled, 0);
        assert!(!parent.cancelled.load(Ordering::Relaxed));

        let abort2 = Arc::new(AtomicBool::new(false));
        let child2 = parent.with_abort(abort2);
        parent.cancelled.store(true, Ordering::Relaxed);
        assert!(child2.is_cancelled());
    }

    #[test]
    fn car_isochrone_via_bans_and_car_turn_time_match_route() {
        use crate::car::CarWay;
        use crate::kinds::{N_CAR_BAN, N_SIGNALS, N_VIA_BAN};
        use crate::route::measure;
        use crate::search::Search;
        use crate::test_support::at;

        // 0 -e0- 1 -e1- 2 -e2- 3 eastward, plus detour 1 -e3- 4 -e4- 2 and extra branches
        // so car has more via-states than bike (both when bike has 0 and when bike has 1).
        for with_bike_ban in [false, true] {
            let mut net = Network::new(&[
                [-902_000_000, 386_000_000],
                [-901_990_000, 386_000_000],
                [-901_980_000, 386_000_000],
                [-901_970_000, 386_000_000],
                [-901_985_000, 386_008_000],
                [-901_985_000, 385_992_000],
            ]);
            for &(a, b) in &[(0, 1), (1, 2), (2, 3), (1, 4), (4, 2), (1, 5), (5, 2)] {
                net.edge(a, b);
            }
            let mut g = net.build();
            g.car_ways = vec![
                CarWay {
                    fwd: 50,
                    bwd: 50,
                    flags: 0,
                    _pad: 0,
                };
                g.n_ways()
            ]
            .leak();
            let mut flags = g.node_flags.to_vec();
            flags[1] |= u32::from(N_SIGNALS);
            flags[2] |= u32::from(N_SIGNALS);
            // Car has two distinct via-way bans (2+ car_via_states): e0->e1->e2 and e0->e5->e6.
            let car_ex = crate::via_bans::expand(
                &[vec![0, 2, 4], vec![0, 10, 12]],
                g.n_edges() * 2,
                |de| g.head(de),
                |de| g.out_arcs(g.head(de)).to_vec(),
            );
            assert!(car_ex.states.len() >= 2);
            for v in car_ex.junctions {
                flags[v as usize] |= u32::from(N_CAR_BAN);
            }
            g.car_via_states = car_ex.states.leak();
            g.car_via_turns = car_ex.turns.leak();
            g.car_via_back = car_ex.back.leak();
            g.car_via_clones = car_ex.clones.leak();

            if with_bike_ban {
                // Bike has strictly fewer via-states than car.
                let bike_ex = crate::via_bans::expand(&[vec![0, 6, 8]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
                assert!(bike_ex.states.len() < g.car_via_states.len());
                for v in bike_ex.junctions {
                    flags[v as usize] |= u32::from(N_VIA_BAN);
                }
                g.via_states = bike_ex.states.leak();
                g.via_turns = bike_ex.turns.leak();
                g.via_back = bike_ex.back.leak();
                g.via_clones = bike_ex.clones.leak();
            }
            g.node_flags = flags.leak();

            let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
            let src = at(&g, 0, 0.5);
            let dst = at(&g, 2, 0.5);

            // Both paused (`budget = 3`, exercising `earliest_with` over car via-states)
            // and completed trees must never panic OOB and must match `route::measure`.
            let mut paused = Tree::new(&g);
            paused.forward_time_capped(&g, &m, &src, 600.0, 1.5, 3);
            assert!(!paused.finished());
            let (_, earliest) = paused.unsettled_bound(&g, &m, &src, 600.0, None).unwrap();
            let how = Sampling {
                seconds: 600.0,
                step: 50.0,
                top_speed: f64::from(crate::car::MAX_KMH) / 3.6,
                margin: 200.0,
            };
            let mut pts = Vec::new();
            let mut runs = Vec::new();
            let mut beside = Vec::new();
            paused
                .timed_streets_into_parallel(
                    &g,
                    &m,
                    &src,
                    how,
                    None,
                    TimedHints {
                        earliest: Some(earliest),
                        ..TimedHints::default()
                    },
                    2,
                    &mut pts,
                    &mut runs,
                    &mut beside,
                )
                .unwrap();
            assert!(!pts.is_empty());

            // Full tree: timed_streets and to_point must match Search::route + route::measure.
            let mut full = Tree::new(&g);
            full.forward_time(&g, &m, &src, 600.0);
            let (_, len_t, time_t) = full.to_point(&g, &m, &dst).unwrap();
            let mut search = Search::new(&g);
            let found = search.route(&g, &m, &src, &dst).unwrap();
            let (len_r, time_r) = measure(&g, &m, &found, &src, &dst);
            assert!((f64::from(len_t) - len_r).abs() < 1e-2, "{len_t} vs {len_r}");
            assert!((f64::from(time_t) - time_r).abs() < 1e-2, "{time_t} vs {time_r}");

            let mut e2_mid_time = None;
            full.timed_streets(
                &g,
                &m,
                &src,
                how,
                None,
                |e, timed| {
                    if e == 2 {
                        for pt in timed {
                            if (pt.frac - 0.5).abs() < 0.05 {
                                e2_mid_time = Some((pt.time, pt.exact));
                            }
                        }
                    }
                },
                |_| {},
            )
            .unwrap();
            let (sampled_t, exact) = e2_mid_time.expect("edge 2 sampled");
            assert!(exact);
            assert!((f64::from(sampled_t) - time_r).abs() < 1.0, "{sampled_t} vs {time_r}");
        }
    }

    #[test]
    fn car_tree_earliest_and_fastest_enforce_car_ends() {
        use crate::car::{CAR_ENDS_ONLY, CarWay, Ends};
        use crate::test_support::at;

        // Public ring 0 -e0- 1 -e1- 2 -e2- 3 (long), private shortcut 1 -e3- 2 (area 7),
        // and private origin branch 4 -e4- 0 (area 9).
        let mut net = Network::new(&[
            [-902_000_000, 386_000_000],
            [-901_990_000, 386_000_000],
            [-901_980_000, 386_000_000],
            [-901_970_000, 386_000_000],
            [-902_010_000, 386_000_000],
            [-901_985_000, 386_015_000],
        ]);
        net.edge(0, 1); // e0: public
        net.edge(1, 5); // e1: public detour
        net.edge(5, 2); // e2: public detour
        net.edge(2, 3); // e3: public
        net.edge(1, 2); // e4: private shortcut (area 7)
        net.edge(4, 0); // e5: private origin lot (area 9)
        let mut g = net.build();
        let mut car_ways = vec![
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            };
            g.n_ways()
        ];
        car_ways[g.edge_way(4) as usize].flags = CAR_ENDS_ONLY;
        car_ways[g.edge_way(5) as usize].flags = CAR_ENDS_ONLY;
        g.car_ways = car_ways.leak();
        g.car_ends = vec![[4, 7], [5, 9]].leak();

        let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
        let src_priv = at(&g, 5, 0.5);
        let dst_pub = at(&g, 3, 0.5);
        let shortcut_mid = at(&g, 4, 0.5);

        // Starting in private area 9: can exit area 9 onto public roads and reach dst_pub,
        // but MUST NOT cut through private area 7 (edge 4).
        let mut tree = Tree::new(&g);
        tree.set_car_ends(Ends::from(&m, src_priv.edge));
        tree.forward_time(&g, &m, &src_priv, 600.0);
        assert!(tree.to_point(&g, &m, &dst_pub).is_some(), "must exit own private lot");
        assert!(tree.to_point(&g, &m, &shortcut_mid).is_none(), "must not enter other private lot");
        let (_, len, _) = tree.to_point(&g, &m, &dst_pub).unwrap();
        let detour_len = 0.5 * g.edge_len(5) + g.edge_len(0) + g.edge_len(1) + g.edge_len(2) + 0.5 * g.edge_len(3);
        assert!((len - detour_len).abs() < 1e-2, "must take public detour ({len} vs {detour_len})");

        // Fastest and Earliest must also never enter private area 7.
        let fastest = Fastest::new(&g, &m, &src_priv, 600.0, &SearchControl::default());
        assert!(fastest.reached().all(|de| de >> 1 != 4), "Fastest entered private shortcut");

        let mut capped = Tree::new(&g);
        capped.set_car_ends(Ends::from(&m, src_priv.edge));
        capped.forward_time_capped(&g, &m, &src_priv, 600.0, 1.5, 2);
        let (_, earliest) = capped.unsettled_bound(&g, &m, &src_priv, 600.0, None).unwrap();
        assert!(earliest.reached().all(|de| de >> 1 != 4), "Earliest entered private shortcut");
    }

    #[test]
    fn edge_direct_and_earliest_respect_car_via_bans() {
        use crate::car::CarWay;
        use crate::kinds::N_CAR_BAN;

        let mut net = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [15_000, 8_000]]);
        for &(a, b) in &[(0, 1), (1, 2), (2, 3), (1, 4), (4, 2)] {
            net.edge(a, b);
        }
        let mut g = net.build();
        g.car_ways = vec![
            CarWay {
                fwd: 40,
                bwd: 40,
                flags: 0,
                _pad: 0,
            };
            g.n_ways()
        ]
        .leak();
        let car_ex = crate::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let mut flags = g.node_flags.to_vec();
        for v in car_ex.junctions {
            flags[v as usize] |= u32::from(N_CAR_BAN);
        }
        g.node_flags = flags.leak();
        g.car_via_states = car_ex.states.leak();
        g.car_via_turns = car_ex.turns.leak();
        g.car_via_back = car_ex.back.leak();
        g.car_via_clones = car_ex.clones.leak();

        let car = Metric::cached(&g, Params::builtin("car", None).unwrap());
        let src = Snap {
            edge: 0,
            frac: 0.5,
            point: g.coord(g.edge_from(0)),
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };
        let mut tree = Tree::new(&g);
        tree.forward_time(&g, &car, &src, 600.0);
        let mut reader = car.fast_reader();
        let ed = EdgeDirect::new(&tree, &g, &car, &mut reader, 2);
        let detour_len = 0.5 * g.edge_len(0) + g.edge_len(3) + g.edge_len(4) + 0.5 * g.edge_len(2);
        let (_, len) = ed.at(0.5).unwrap();
        assert!((len - detour_len).abs() < 1e-3, "EdgeDirect must respect car via-bans ({len} vs {detour_len})");

        // Capped forward tree + earliest_with + timed_streets also respect car via-bans.
        let mut capped = Tree::new(&g);
        capped.forward_time_capped(&g, &car, &src, 600.0, 1.0, 1);
        let (_, earliest) = capped.unsettled_bound(&g, &car, &src, 600.0, None).unwrap();
        assert!(earliest.get(4).is_finite());
        let how = Sampling {
            seconds: 600.0,
            step: 50.0,
            top_speed: 15.0,
            margin: 100.0,
        };
        let mut visited_e2 = false;
        capped
            .timed_streets_with_hints(
                &g,
                &car,
                &src,
                how,
                None,
                TimedHints {
                    earliest: Some(earliest),
                    ..TimedHints::default()
                },
                |e, pts| {
                    if e == 2 && !pts.is_empty() {
                        visited_e2 = true;
                    }
                },
                |_| {},
            )
            .unwrap();
        assert!(visited_e2);
    }

    #[test]
    fn backward_tree_and_timed_streets_respect_oneway_and_slope() {
        use crate::graph::{FOOT_BWD, W_BIKE_BWD};
        use crate::search::Search;

        // Directed one-way street 0 -> 1 -> 2, and a steep sloped two-way street 2 <-> 3
        // where 2 -> 3 is uphill (+60 m over ~500 m) and 3 -> 2 is downhill (-60 m).
        let mut net = Network::new(&[
            [-902_000_000, 386_000_000],
            [-901_995_000, 386_000_000],
            [-901_990_000, 386_000_000],
            [-901_985_000, 386_000_000],
        ]);
        let e0 = net.edge(0, 1);
        e0.way.flags &= !W_BIKE_BWD; // one-way 0 -> 1 (no dismount push either)
        e0.way.foot &= !FOOT_BWD;
        net.edge(1, 2); // two-way 1 <-> 2 so top -> mid can descend downhill onto edge 1
        let e2 = net.edge(2, 3);
        e2.climb = crate::kinds::Climb {
            up: 60.0,
            down: 0.0,
            avg_slope: 12.0,
            max_up_fwd: 12.0,
            max_up_bwd: 0.0,
        }; // uphill 2 -> 3, downhill 3 -> 2
        let g = net.build();

        let m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
        let p_a = Snap {
            edge: 0,
            frac: 0.2,
            point: interpolate(g.coord(0), g.coord(1), 0.2),
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };
        let p_mid = Snap {
            edge: 1,
            frac: 0.5,
            point: interpolate(g.coord(1), g.coord(2), 0.5),
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };
        let p_top = Snap {
            edge: 2,
            frac: 0.8,
            point: interpolate(g.coord(2), g.coord(3), 0.8),
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        };

        // Measure exact forward routes via `Search::route`.
        let mut search = Search::new(&g);
        let r_a_to_mid = search.route(&g, &m, &p_a, &p_mid).unwrap();
        let (_, t_a_to_mid) = crate::route::measure(&g, &m, &r_a_to_mid, &p_a, &p_mid);
        assert!(search.route(&g, &m, &p_mid, &p_a).is_none(), "one-way must block mid -> a");

        let r_mid_to_top = search.route(&g, &m, &p_mid, &p_top).unwrap();
        let (_, t_mid_to_top) = crate::route::measure(&g, &m, &r_mid_to_top, &p_mid, &p_top);
        let r_top_to_mid = search.route(&g, &m, &p_top, &p_mid).unwrap();
        let (_, t_top_to_mid) = crate::route::measure(&g, &m, &r_top_to_mid, &p_top, &p_mid);
        assert!(
            t_mid_to_top > t_top_to_mid + 5.0,
            "uphill mid->top ({t_mid_to_top}) must be noticeably slower than downhill top->mid ({t_top_to_mid})"
        );

        // Backward tree into `p_mid`: reaches `p_a` at exact `t_a_to_mid`, and reaches `p_top` downhill.
        let mut bwd = Tree::new(&g);
        bwd.backward_time_capped(&g, &m, &p_mid, 600.0, 1.5, 1000);
        assert!(bwd.is_backward());
        let (_, _, t_bwd_a) = bwd.from_point(&g, &m, &p_a).unwrap();
        assert!((f64::from(t_bwd_a) - t_a_to_mid).abs() < 0.2, "{t_bwd_a} vs {t_a_to_mid}");

        // Backward tree into `p_a`: cannot reach `p_mid` because 0 -> 1 -> 2 is one-way!
        let mut bwd_a = Tree::new(&g);
        bwd_a.backward_time_capped(&g, &m, &p_a, 600.0, 1.5, 1000);
        assert!(
            bwd_a.from_point(&g, &m, &p_mid).is_none(),
            "backward into p_a must not traverse one-way backwards"
        );

        // Backward timed_streets into `p_top` at horizon strictly between downhill and uphill:
        // `p_mid` must NOT be in-time for reaching `p_top` (uphill), even though `p_top -> p_mid` (downhill) fits.
        let mid_horizon = ((t_top_to_mid + t_mid_to_top) * 0.5) as f32;
        let mut bwd_top = Tree::new(&g);
        bwd_top.backward_time_capped(&g, &m, &p_top, mid_horizon, 1.5, 1000);
        let how = Sampling {
            seconds: mid_horizon,
            step: 2.0,
            top_speed: 30.0 / 3.6,
            margin: 50.0,
        };
        let mut edge1_min_time = INF;
        bwd_top
            .timed_streets(
                &g,
                &m,
                &p_top,
                how,
                None,
                |e, pts| {
                    if e == 1 {
                        for pt in pts {
                            if (pt.frac - 0.5).abs() < 0.08 {
                                edge1_min_time = edge1_min_time.min(pt.time);
                            }
                        }
                    }
                },
                |_| {},
            )
            .unwrap();
        assert!(
            edge1_min_time > mid_horizon,
            "uphill p_mid -> p_top ({t_mid_to_top}s) must exceed mid_horizon ({mid_horizon}s), got {edge1_min_time}"
        );

        // At horizon >= t_mid_to_top, `p_mid` IS in-time in backward timed_streets into `p_top`.
        let hi_horizon = (t_mid_to_top + 10.0) as f32;
        bwd_top.backward_time_capped(&g, &m, &p_top, hi_horizon, 1.5, 1000);
        let mut at_mid = INF;
        bwd_top
            .timed_streets(
                &g,
                &m,
                &p_top,
                Sampling { seconds: hi_horizon, ..how },
                None,
                |e, pts| {
                    if e == 1 {
                        for pt in pts {
                            if (pt.frac - 0.5).abs() < 0.08 {
                                at_mid = at_mid.min(pt.time);
                            }
                        }
                    }
                },
                |_| {},
            )
            .unwrap();
        assert!(
            (f64::from(at_mid) - t_mid_to_top).abs() < 3.0 && at_mid <= hi_horizon,
            "expected ~{t_mid_to_top}s at p_mid, got {at_mid}"
        );

        // `backward_time_reach` + `resume` + `widen` consistency check.
        let mut reach = Tree::new(&g);
        let paused = reach.backward_time_reach(&g, &m, &p_top, 600.0, &[p_mid], &[p_a]);
        let (_, _, t_reach_mid) = reach.from_point(&g, &m, &p_mid).unwrap();
        assert!((f64::from(t_reach_mid) - t_mid_to_top).abs() < 0.2);
        if paused {
            reach.resume(&g, &m);
        }
        let (_, _, t_reach_a) = reach.from_point(&g, &m, &p_a).unwrap();
        let r_a_to_top = search.route(&g, &m, &p_a, &p_top).unwrap();
        let (_, t_a_to_top) = crate::route::measure(&g, &m, &r_a_to_top, &p_a, &p_top);
        assert!((f64::from(t_reach_a) - t_a_to_top).abs() < 0.2);

        // Capped backward search with tiny budget + `widen` settles more and produces identical result.
        let mut widen_tree = Tree::new(&g);
        widen_tree.backward_time_capped(&g, &m, &p_top, 600.0, 1.5, 1);
        assert!(!widen_tree.finished());
        let (_, earliest) = widen_tree.unsettled_bound(&g, &m, &p_top, 600.0, None).unwrap();
        assert!(earliest.entered > 0);
        assert!(widen_tree.widen(&g, &m, 2.0, 1000));
        let (_, _, t_widen_a) = widen_tree.from_point(&g, &m, &p_a).unwrap();
        assert!((f64::from(t_widen_a) - t_a_to_top).abs() < 0.2);
    }
}
