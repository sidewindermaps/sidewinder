//! `passPlaces` on a loop (#209, docs/API.md, "Places on a loop"): a loop
//! that passes a few places worth seeing, chosen by the engine, and says which.
//!
//! The loop is planned as asked first (the plain loop: exactly the answer
//! without `passPlaces`). Then the places within the loop's reach come from
//! the place source, around the start, and meet the floors as a route's
//! do. For each of `HEADINGS` headings, the places near the triangle a
//! loop on that heading starts from are a set: the best at most `max`, by
//! worth less a price for how far each is off it, `APART_M` apart. The
//! seed picks a set, fresh places first, then fresh directions, so "try
//! another" gives other places. The loop is planned again on that set's
//! heading, its places as pass-by points (`loops::plan_past`): the same
//! length, reuse and turn rules as any loop, so the places fit inside the
//! rider's length. Each loop the search makes within the target is checked
//! against the plain loop as the rider would see it (by bike, no more busy
//! riding or unlit busy crossings; on every trip, no more spurs; and more
//! worth named than the plain loop passes anyway), and one that fails
//! sways to another direction. With none, one more set, `SETS_TRIED` in
//! all, then the plain loop. Nothing here fails a request that the plain
//! loop answers.

use super::*;
use crate::shape::shape;
use sidewinder_core::loops::{self, Target};
use sidewinder_core::search::{Search, SearchStopped};

/// Places asked of the source around a loop's start: its bins spread them
/// by bearing.
const LOOP_LIMIT: usize = 60;
/// Headings a set is made for, evenly around the start.
const HEADINGS: usize = 24;
/// Sets planned past, at most, before the answer is the plain loop.
const SETS_TRIED: usize = 2;
/// A loop can bend this share of its first radius out to pass a place
/// (`pull`), within `PULL_M`.
const PULL_SHARE: f64 = 0.25;
const PULL_M: std::ops::RangeInclusive<f64> = 150.0..=1500.0;
/// Speeds that price a place's distance off a loop's triangle, m/s: the
/// loop planner's own guesses (`Target::estimated_metres`).
const BIKE_MS: f64 = 4.0;
const WALK_MS: f64 = 1.25;

/// A loop as `/v1/loop` asked for it, and its plain answer.
pub(crate) struct LoopTrip<'a> {
    pub p: &'a Params,
    pub map: &'a Map,
    pub m: &'a Arc<Metric<'static>>,
    pub start: &'a Snap,
    pub target: Target,
    pub seed: i64,
    pub control: &'a SearchControl,
}

/// A place a loop can pass.
struct Spot {
    row: Value,
    id: String,
    name: String,
    src: u64,
    worth: f64,
    outline: Option<Arc<Outline>>,
    point: [f64; 2],
    fitter: Fitter,
}

/// One heading's set: indexes into the spots, best first.
#[derive(Clone, Debug, PartialEq)]
struct Set {
    heading: f64,
    spots: Vec<usize>,
    score: f64,
}

/// What a loop past places came to: the route to answer (None: the plain
/// loop), and its `passPlaces`.
pub(crate) struct LoopOutcome {
    pub route: Option<Route>,
    pub outcome: Outcome,
}

/// The circle's line the source is asked along: from the start, round an
/// octagon at half `reach`, so a corridor of a little over half `reach`
/// covers the whole disc, and the source's bins spread places by bearing.
fn around(start: [f64; 2], reach: f64) -> (Vec<[f64; 2]>, f64) {
    let ring = reach / 2.0;
    let mut line = vec![start];
    for k in 0..=8 {
        line.push(loops::destination(start, ring, k as f64 * std::f64::consts::FRAC_PI_4));
    }
    (line, reach * 0.54)
}

/// The best set for a heading: spots within `pull` of the triangle's line,
/// valued at their worth less `PER_MINUTE` a minute of the way out to them
/// and back (beyond `within`) at `speed`, the best first, `APART_M` apart,
/// at most `max`, and only those worth more than their way.
fn set_for(spots: &[Spot], triangle: &[[f64; 2]], ask: &Ask, pull: f64, speed: f64) -> (Vec<usize>, f64) {
    let mut valued: Vec<(f64, usize)> = spots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let off = s.fitter.closest(triangle, 0..=triangle.len() - 1).0;
            let value = s.worth - PER_MINUTE * 2.0 * (off - ask.within).max(0.0) / speed / 60.0;
            (off <= pull && value > 0.0).then_some((value, i))
        })
        .collect();
    valued.sort_by(|a, b| b.0.total_cmp(&a.0).then(spots[a.1].id.cmp(&spots[b.1].id)));
    let mut chosen: Vec<usize> = Vec::new();
    let mut score = 0.0;
    for (value, i) in valued {
        if chosen.len() == ask.max {
            break;
        }
        if chosen.iter().any(|&j| haversine(spots[i].point, spots[j].point) < APART_M) {
            continue;
        }
        chosen.push(i);
        score += value;
    }
    (chosen, score)
}

/// The sets in the order seeds take them: the best first, then each time
/// the one sharing the fewest places with those before it, then the one
/// farthest round from their headings, then the best.
fn seed_order(mut sets: Vec<Set>) -> Vec<Set> {
    let mut order: Vec<Set> = Vec::new();
    while !sets.is_empty() {
        let shown: Vec<usize> = order.iter().flat_map(|s| s.spots.iter().copied()).collect();
        let gap = |s: &Set| {
            order
                .iter()
                .map(|o| {
                    let d = (s.heading - o.heading).rem_euclid(std::f64::consts::TAU);
                    d.min(std::f64::consts::TAU - d)
                })
                .fold(std::f64::consts::PI, f64::min)
        };
        // Headings in steps of 15 degrees, so near-equal gaps fall to the score.
        let key = |s: &Set| {
            (
                s.spots.iter().filter(|i| shown.contains(i)).count(),
                -(gap(s).to_degrees() / 15.0).round() as i64,
            )
        };
        let next = (0..sets.len())
            .min_by(|&a, &b| key(&sets[a]).cmp(&key(&sets[b])).then(sets[b].score.total_cmp(&sets[a].score)).then(a.cmp(&b)))
            .expect("a set");
        order.push(sets.remove(next));
    }
    order
}

/// Spots within `within` of a loop's line: (index, metres along).
fn passed_on(spots: &[Spot], line: &[[f64; 2]], cum: &[f64], within: f64) -> Vec<(usize, f64)> {
    spots
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let (at, off, _) = s.fitter.on_line(line, cum);
            (off <= within).then_some((i, at))
        })
        .collect()
}

/// Places a loop names: (index into the spots, whether planned past), and
/// their worth together.
type Naming = (Vec<(usize, bool)>, f64);

/// The places a loop names: those it was planned past first, then the
/// others it passes anyway by worth, `APART_M` apart, at most `max`; and
/// their worth.
fn named_on(spots: &[Spot], planned: &[usize], anyway: &[(usize, f64)], max: usize) -> Naming {
    let mut named: Vec<(usize, bool)> = planned.iter().map(|&i| (i, true)).collect();
    let mut rest: Vec<usize> = anyway.iter().map(|a| a.0).filter(|i| !planned.contains(i)).collect();
    rest.sort_by(|&a, &b| spots[b].worth.total_cmp(&spots[a].worth).then(spots[a].id.cmp(&spots[b].id)));
    for i in rest {
        if named.len() >= max {
            break;
        }
        if named.iter().any(|&(j, _)| haversine(spots[i].point, spots[j].point) < APART_M) {
            continue;
        }
        named.push((i, false));
    }
    named.truncate(max);
    let worth = named.iter().map(|&(i, _)| spots[i].worth).sum();
    (named, worth)
}

impl App {
    /// `passPlaces` on a loop whose plain answer is `plain`.
    pub(crate) fn loop_past_places(&self, ask: &Ask, trip: &LoopTrip, plain: &Route) -> Result<LoopOutcome, Problem> {
        let (map, m) = (trip.map, trip.m);
        let mut out = Outcome {
            legs: None,
            named: Vec::new(),
            dropped: Vec::new(),
            budget: 0.0,
            plain: (plain.distance, plain.time),
            unknown: Vec::new(),
            error: None,
            snapshot: None,
            credits: Vec::new(),
            work: 0,
            duration: plain.time,
            for_loop: true,
        };
        let done = |out: Outcome| Ok(LoopOutcome { route: None, outcome: out });
        let Some(source) = &self.place_source else { return done(out) };

        // Places within the loop's reach, around the start.
        let foot = trip.p.foot;
        let first = loops::first_radius(trip.target, foot);
        let pull = (first * PULL_SHARE).clamp(*PULL_M.start(), *PULL_M.end());
        let (line, corridor) = around(trip.start.point, first + pull);
        let qualifies = |score: Option<f64>, quality: Option<f64>| {
            let sight = score.is_some_and(|s| s >= ask.min_detour_score);
            if ask.interests.is_empty() {
                sight
            } else {
                sight || quality.is_some_and(|x| x >= ask.min_quality)
            }
        };
        let along = AlongAsk {
            corridor,
            limit: LOOP_LIMIT,
            interests: &ask.interests,
            exclude: &ask.exclude,
            chains: ask.chains,
            every: false,
            qualifies: &qualifies,
        };
        let along = match source.along(&line, &along) {
            Ok(Some(a)) => a,
            Ok(None) => return done(out),
            Err(code) => {
                out.error = Some(code);
                return done(out);
            }
        };
        out.snapshot = Some(along.stamp);
        let found = match along.found {
            Ok(found) => found,
            Err(code) => {
                out.error = Some(code);
                return done(out);
            }
        };
        out.unknown = found.unknown;
        let credits = found.credits;
        let mut spots: Vec<Spot> = found
            .places
            .into_iter()
            .map(|p| {
                let outline = p.outline.and_then(|o| Outline::new(p.point, o)).map(Arc::new);
                let fitter = Fitter::new(p.point, outline.as_deref());
                Spot {
                    worth: p.score.or(p.quality).unwrap_or(0.0),
                    id: p.id,
                    name: p.name,
                    src: p.sources,
                    outline,
                    point: p.point,
                    fitter,
                    row: p.row,
                }
            })
            .collect();
        spots.sort_by(|a, b| b.worth.total_cmp(&a.worth).then(a.id.cmp(&b.id)));

        // What the plain loop passes anyway.
        let plain_shaped = shape(map.g, m, std::slice::from_ref(plain), &map.crossings);
        let plain_measures = measure(&plain_shaped);
        let anyway = passed_on(&spots, &plain_measures.line, &plain_measures.cum, ask.within);
        let (plain_named, plain_worth) = named_on(&spots, &[], &anyway, ask.max);
        let finish = |out: &mut Outcome, named: &[(usize, bool)], dropped: &[(usize, &'static str)]| {
            out.named = named
                .iter()
                .map(|&(i, planned)| Named {
                    row: spots[i].row.clone(),
                    outline: spots[i].outline.clone(),
                    point: spots[i].point,
                    planned,
                    extra: 0.0,
                })
                .collect();
            // Each place let go once, for the first reason, and none named.
            let mut seen: Vec<usize> = named.iter().map(|n| n.0).collect();
            out.dropped = dropped
                .iter()
                .filter(|d| {
                    let fresh = !seen.contains(&d.0);
                    seen.push(d.0);
                    fresh
                })
                .map(|&(i, why)| json!({"id": spots[i].id, "name": spots[i].name, "reason": why}))
                .collect();
            out.credits = credits(named.iter().fold(0u64, |s, &(i, _)| s | spots[i].src));
        };
        if plain_named.len() >= ask.max {
            finish(&mut out, &plain_named, &[]);
            return done(out);
        }

        // A set for each heading, in the order seeds take them.
        let speed = if foot { WALK_MS } else { BIKE_MS };
        let mut sets: Vec<Set> = Vec::new();
        for k in 0..HEADINGS {
            let heading = k as f64 * std::f64::consts::TAU / HEADINGS as f64;
            let [a, b] = loops::first_anchors(trip.start.point, trip.target, foot, heading);
            let triangle = [trip.start.point, a, b, trip.start.point];
            let (chosen, score) = set_for(&spots, &triangle, ask, pull, speed);
            if !chosen.is_empty() {
                sets.push(Set { heading, spots: chosen, score });
            }
        }
        let order = seed_order(sets);
        if order.is_empty() {
            finish(&mut out, &plain_named, &[]);
            return done(out);
        }

        let mut dropped: Vec<(usize, &'static str)> = Vec::new();
        // The seed's set, then one half the order on, so the seed after
        // this one (whose set is the next) doesn't answer the same loop.
        let n = order.len() as i64;
        let stride = (n / 2).max(1);
        for t in 0..SETS_TRIED.min(order.len()) {
            let set = &order[(trip.seed.rem_euclid(n) + t as i64 * stride).rem_euclid(n) as usize];
            // Each place as a pass-by point, at its outline's edge where it has one.
            let within = ask.within - PLANNED_MARGIN_M;
            let mut planned: Vec<usize> = Vec::new();
            let mut points: Vec<Pass> = Vec::new();
            for &i in &set.spots {
                let s = &spots[i];
                let pass = map.holds(s.point).then(|| match s.outline.as_deref() {
                    Some(o) => outline_pass(&map.snapper, map.g, m, o, within),
                    None => Pass::near(&map.snapper, map.g, m, s.point, within),
                });
                match pass.filter(|p| !p.is_empty()) {
                    Some(p) => {
                        planned.push(i);
                        points.push(p);
                    }
                    None => dropped.push((i, pass_by::UNREACHABLE)),
                }
            }
            if points.is_empty() {
                continue;
            }
            // A loop is judged as the rider will see it: the guard against
            // the plain loop, then what it names against the plain loop's.
            let judge = |route: &Route| -> Result<Naming, Option<&'static str>> {
                let measures = measure(&shape(map.g, m, std::slice::from_ref(route), &map.crossings));
                if let Some(why) = guard(ask, &plain_measures, &measures, plain.distance) {
                    return Err(Some(why));
                }
                let on_line = passed_on(&spots, &measures.line, &measures.cum, ask.within);
                let kept: Vec<usize> = planned.iter().copied().filter(|i| on_line.iter().any(|o| o.0 == *i)).collect();
                if kept.is_empty() {
                    return Err(None);
                }
                let (named, worth) = named_on(&spots, &kept, &on_line, ask.max);
                if worth <= plain_worth { Err(None) } else { Ok((named, worth)) }
            };
            // Why the last loop that kept to the length was turned down.
            let mut last_why: Option<&'static str> = None;
            let mut accept = |route: &Route| match judge(route) {
                Ok(_) => true,
                Err(why) => {
                    last_why = why.or(last_why);
                    false
                }
            };
            let before = trip.control.work.used();
            let mut search = map.searches.lock().unwrap().pop().unwrap_or_else(|| Search::new(map.g));
            search.control = trip.control.clone();
            let result = loops::plan_past(map.g, m, &map.snapper, &mut search, trip.start, trip.target, set.heading, &points, &mut accept);
            map.return_search(search);
            out.work += trip.control.work.used().saturating_sub(before);
            let past = match result {
                Err(SearchStopped::Cancelled) => return Err(crate::stopped(SearchStopped::Cancelled)),
                Err(SearchStopped::Exhausted) => {
                    dropped.extend(planned.iter().map(|&i| (i, WORK)));
                    break;
                }
                Ok(None) => {
                    // No loop of the length asked passes them, or none passed the guard.
                    dropped.extend(planned.iter().map(|&i| (i, last_why.unwrap_or(pass_by::TOO_COSTLY))));
                    continue;
                }
                Ok(Some(past)) => past,
            };
            let Ok((named, _)) = judge(&past.route) else {
                // `accept` said yes to it.
                continue;
            };
            dropped.extend(planned.iter().filter(|i| !named.iter().any(|n| n.0 == **i)).map(|&i| (i, pass_by::UNREACHABLE)));
            finish(&mut out, &named, &dropped);
            out.duration = past.route.time;
            return Ok(LoopOutcome {
                route: Some(past.route),
                outcome: out,
            });
        }
        finish(&mut out, &plain_named, &dropped);
        done(out)
    }
}

/// Why a loop past places fails against the plain loop, if it does: by
/// bike (`busyGuard`), more busy riding than the plain loop's plus
/// `BUSY_SLACK_M` and `LOOP_BUSY_SHARE` of its length, or more unlit busy
/// crossings; on every trip, more spurs.
fn guard(ask: &Ask, plain: &Measures, route: &Measures, plain_distance: f64) -> Option<&'static str> {
    if ask.guard && route.busy_m > plain.busy_m + BUSY_SLACK_M + LOOP_BUSY_SHARE * plain_distance {
        return Some(BUSY_STREETS);
    }
    if ask.guard && route.unlit.len() > plain.unlit.len() {
        return Some(UNLIT_CROSSINGS);
    }
    if route.spurs.len() > plain.spurs.len() {
        return Some(SPUR);
    }
    None
}

/// Busy riding a loop past places may add, as a share of the plain loop's
/// length, beside `BUSY_SLACK_M`: two loops of one length differ by more
/// than one route and the same route bent.
const LOOP_BUSY_SHARE: f64 = 0.01;

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(id: &str, point: [f64; 2], worth: f64) -> Spot {
        Spot {
            row: json!({"id": id}),
            id: id.into(),
            name: id.into(),
            src: 0,
            worth,
            outline: None,
            point,
            fitter: Fitter::new(point, None),
        }
    }

    #[test]
    fn seeds_take_fresh_places_first_then_fresh_directions() {
        let set = |heading: f64, spots: Vec<usize>, score: f64| Set { heading, spots, score };
        let order = seed_order(vec![
            set(0.0, vec![0, 1], 15.0),
            set(0.3, vec![0, 1], 14.0),
            set(3.0, vec![2], 7.0),
            set(1.5, vec![1, 3], 13.0),
        ]);
        let headings: Vec<f64> = order.iter().map(|s| s.heading).collect();
        // The best; then the one with no place shown; then one place shown;
        // then the same places, the farthest round first.
        assert_eq!(headings, vec![0.0, 3.0, 1.5, 0.3]);
    }

    #[test]
    fn a_set_keeps_to_the_triangle_worth_and_spacing() {
        let k = 1.0 / (111_320.0 * 38.6f64.to_radians().cos());
        let at = |x: f64, y: f64| [-90.0 + x * k, 38.6 + y / 110_540.0];
        // A triangle east and north-east of the start, 1 km sides.
        let triangle = [at(0.0, 0.0), at(1000.0, 0.0), at(500.0, 866.0), at(0.0, 0.0)];
        let spots = vec![
            spot("on", at(500.0, 10.0), 7.0),
            spot("near-on", at(560.0, 20.0), 9.0),
            spot("off", at(500.0, -400.0), 9.0),
            spot("far", at(300.0, -100.0), 6.0),
            spot("corner", at(1000.0, 30.0), 6.0),
        ];
        let ask = PassPlaces::default().check(false).unwrap();
        let (chosen, score) = set_for(&spots, &triangle, &ask, 250.0, BIKE_MS);
        let ids: Vec<&str> = chosen.iter().map(|&i| spots[i].id.as_str()).collect();
        // "off" is beyond the pull; "on" is under 180 m from "near-on", which is worth more.
        // Best first: "far", 60 m beyond `within`, is worth a little less than its 6.
        assert_eq!(ids, vec!["near-on", "corner", "far"]);
        assert!(score < 9.0 + 6.0 + 6.0 && score > 9.0 + 6.0);
    }

    #[test]
    fn the_circle_asked_covers_the_disc() {
        let start = [-90.25, 38.6];
        let (line, corridor) = around(start, 2000.0);
        assert_eq!(line[0], start);
        let f = |p: [f64; 2]| Fitter::new(p, None).closest(&line, 0..=line.len() - 1).0;
        for bearing in 0..36 {
            for r in [0.0, 500.0, 1000.0, 1500.0, 1990.0] {
                let p = loops::destination(start, r, bearing as f64 * 10f64.to_radians());
                assert!(f(p) <= corridor, "{bearing} {r}: {}", f(p));
            }
        }
    }
}
