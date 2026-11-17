//! Pass-by points (#135, design notes): the search over
//! (direction, points passed) against a slow reference of its own, with no
//! estimate, under landmarks and under the hierarchy's potentials, at every
//! stage; where a route passes each point; and the stretches that pass one.
use super::potentials::write_pool;
use super::{Random, varied_grid};
use crate::support::{Network, at, close, degrees, unsided, validate};
use sidewinder_core::cost::{self, Metric, Params};
use sidewinder_core::graph::Graph;
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::landmarks;
use sidewinder_core::pass::{Pass, Passes};
use sidewinder_core::search::{Search, Snap};
use sidewinder_core::snap::Snapper;

/// Bellman-Ford over (direction, points passed), on its own arcs: a
/// stretch moves the stage on past every next point it passes, a route
/// never turns back on a stretch, and only the last stage finishes. Shares
/// as `support::reference`.
fn reference(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, points: &[Pass]) -> Option<f64> {
    let k = points.len();
    let after = |mut s: usize, de: u32, lo: f64, hi: f64| {
        while s < k && points[s].passes(de / 2, lo, hi) {
            s += 1;
        }
        s
    };
    let n = g.n_edges() * 2;
    let id = |de: u32, s: usize| s * n + de as usize;
    let (start, finish) = (n * (k + 1), n * (k + 1) + 1);
    let mut arcs = Vec::new();
    let mut arc = |a: usize, b: usize, cost: f64| {
        if cost.is_finite() {
            arcs.push((a, b, cost));
        }
    };
    for de in 0..n as u32 {
        let weight = m.weight(de) as f64;
        let forward = de % 2 == 0;
        if de / 2 == src.edge {
            let (share, lo, hi) = if forward {
                (1.0 - src.frac, src.frac, 1.0)
            } else {
                (src.frac, 0.0, src.frac)
            };
            arc(start, id(de, after(0, de, lo, hi)), weight * share);
            if src.edge == dst.edge {
                let (share, lo, hi) = if forward {
                    (dst.frac - src.frac, src.frac, dst.frac)
                } else {
                    (src.frac - dst.frac, dst.frac, src.frac)
                };
                if share >= 0.0 && after(0, de, lo, hi) == k {
                    arc(start, finish, weight * share);
                }
            }
        }
        for next in 0..n as u32 {
            if g.head(de) != g.tail(next) || next == de ^ 1 {
                continue;
            }
            let turn = m.turn(de, next) as f64;
            let cost = m.weight(next) as f64;
            for s in 0..=k {
                arc(id(de, s), id(next, after(s, next, 0.0, 1.0)), turn + cost);
                if next / 2 == dst.edge {
                    let (share, lo, hi) = if next % 2 == 0 {
                        (dst.frac, 0.0, dst.frac)
                    } else {
                        (1.0 - dst.frac, dst.frac, 1.0)
                    };
                    if after(s, next, lo, hi) == k {
                        arc(id(de, s), finish, turn + cost * share);
                    }
                }
            }
        }
    }
    let mut distance = vec![f64::INFINITY; finish + 1];
    distance[start] = 0.0;
    for _ in 0..=finish {
        let mut changed = false;
        for &(a, b, w) in &arcs {
            if distance[a] + w < distance[b] {
                distance[b] = distance[a] + w;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    distance[finish].is_finite().then_some(distance[finish])
}

/// Metres between two points on the snapping index's local flat measure.
fn flat(q: [f64; 2], p: [f64; 2]) -> f64 {
    let kx = p[1].to_radians().cos() * 111_320.0;
    ((q[0] - p[0]) * kx).hypot((q[1] - p[1]) * 110_540.0)
}

/// The stretches that pass a point, found by sampling each usable one at
/// 400 places: runs of samples within `within` (so never more than is).
/// The small grids are islands to the snapping index, which passes nothing
/// on them; `the_stretches_that_pass_a_point_are_those_within_reach` checks
/// the index's own on a grid that isn't.
fn sampled(g: &Graph, m: &Metric, p: [f64; 2], within: f64) -> Pass {
    let mut stretches = Vec::new();
    for e in 0..g.n_edges() as u32 {
        if !(m.usable(e * 2) || m.usable(e * 2 + 1)) {
            continue;
        }
        let mut spans: Vec<(f64, f64)> = Vec::new();
        let mut run: Option<(f64, f64)> = None;
        for i in 0..=400 {
            let frac = i as f64 / 400.0;
            if flat(at(g, e, frac).point, p) <= within {
                run = Some(run.map_or((frac, frac), |(a, _)| (a, frac)));
            } else if let Some(r) = run.take() {
                spans.push(r);
            }
        }
        spans.extend(run);
        if !spans.is_empty() {
            stretches.push((e, spans));
        }
    }
    Pass::from_stretches(p, within, stretches)
}

/// A point near the grid: a junction moved up to 30 m or so either way.
fn somewhere(g: &Graph, rng: &mut Random) -> [f64; 2] {
    let v = degrees(g.node_coord[rng.next(16) as usize]);
    [v[0] + (rng.next(61) as f64 - 30.0) * 1e-5, v[1] + (rng.next(61) as f64 - 30.0) * 1e-5]
}

/// The search's route passes every point, in order, on the stretch it
/// says, never turns back on a stretch, and costs what the reference does.
fn check(g: &Graph, m: &Metric, search: &mut Search, src: &Snap, dst: &Snap, points: Vec<Pass>, context: &str) -> Option<f64> {
    let expected = reference(g, m, src, dst, &points);
    let passes = Passes::new(points);
    let found = search.route_passing(g, m, src, dst, &passes);
    assert_eq!(found.is_some(), expected.is_some(), "{context}");
    let (found, expected) = (found?, expected?);
    close(found.weight as f64, expected, context);
    validate(g, m, src, dst, &found);
    for w in found.des.windows(2) {
        assert_ne!(w[0], w[1] ^ 1, "{context}: turned back");
    }
    let at = passes.locate(&found.des, src, dst);
    assert!(at.iter().all(Option::is_some), "{context}: {at:?}");
    assert!(at.windows(2).all(|w| w[0] <= w[1]), "{context}: out of order");
    Some(expected)
}

/// Each model, with no estimate, under landmarks and under the pool's
/// potentials, against the reference, for one to three points within 10
/// to 40 m (on the grid's 40-odd metre blocks), on both ends of a trip.
#[test]
fn passing_points_matches_the_reference_under_every_estimate() {
    let (mut routes, mut none, mut potentials) = (0, 0, 0);
    for seed in 1..=10 {
        let g = varied_grid(seed);
        let dir = std::env::temp_dir().join(format!("sidewinder-pass-by-{}-{seed}", std::process::id()));
        let pool = Pool::load(&write_pool(&g, &dir, &["safer", "direct", "explore", "walk-direct", "walk-chill"]), &g).unwrap();
        let path = dir.join("g.alt");
        let mut builder = landmarks::Builder::new_l03(&path, 5, landmarks::stamp_of(&g)).unwrap();
        let models: Vec<Params> = ["safer", "direct", "explore", "walk-direct", "walk-chill"]
            .iter()
            .map(|name| unsided(Params::builtin(name, None).unwrap()))
            .collect();
        for p in &models {
            builder.add(&g, &Metric::cached(&g, cost::profile_only(p)), 8).unwrap();
        }
        builder.finish().unwrap();
        let sets = landmarks::load(&path, &g).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut search = Search::new(&g);
        let mut rng = Random(seed * 7919);
        for p in &models {
            let estimates = [
                ("none", Metric::cached(&g, p.clone())),
                ("landmarks", Metric::cached(&g, p.clone()).with_landmarks(&sets)),
                ("hierarchy", Metric::cached(&g, p.clone()).with_potential(pool.potential_for(&g, p))),
            ];
            potentials += usize::from(estimates[2].1.potential.is_some());
            for trial in 0..32 {
                // Two ends with a way between: most pairs on these grids have none.
                let Some((src, dst)) = (0..50)
                    .map(|_| {
                        (
                            at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                            at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                        )
                    })
                    .find(|(a, b)| search.route(&g, &estimates[0].1, a, b).is_some())
                else {
                    continue;
                };
                let wanted: Vec<([f64; 2], f64)> = (0..1 + rng.next(3))
                    .map(|_| (somewhere(&g, &mut rng), [15.0, 30.0, 50.0][rng.next(3) as usize]))
                    .collect();
                let mut costs = Vec::new();
                for (name, m) in &estimates {
                    let points = wanted.iter().map(|&(q, within)| sampled(&g, m, q, within)).collect();
                    let context = format!("seed {seed} {} {name} trial {trial}", p.rules);
                    costs.push(check(&g, m, &mut search, &src, &dst, points, &context));
                }
                assert!(costs.windows(2).all(|w| w[0].is_some() == w[1].is_some()));
                if costs[0].is_some() {
                    routes += 1;
                } else {
                    none += 1;
                }
            }
        }
    }
    assert!(routes > 400 && none > 100, "{routes} routes, {none} without");
    assert!(potentials >= 30, "{potentials} models under the hierarchy");
}

/// A point on the route as it is changes nothing; a point the route has to
/// leave its way for costs more, and the route passes it; the same point
/// listed twice is passed once.
#[test]
fn a_point_on_the_way_is_free_and_one_off_it_costs() {
    let g = varied_grid(3);
    let m = Metric::cached(&g, Params::builtin("direct", None).unwrap());
    let mut search = Search::new(&g);
    let mut rng = Random(4242);
    let (mut free, mut dearer) = (0, 0);
    for _ in 0..200 {
        let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
        let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
        let Some(plain) = search.route(&g, &m, &src, &dst) else { continue };
        // A point on the route's middle stretch: passed, at no extra cost.
        if plain.des.len() >= 3 {
            let middle = plain.des[plain.des.len() / 2] / 2;
            let q = at(&g, middle, 0.5).point;
            let passes = Passes::new(vec![sampled(&g, &m, q, 10.0), sampled(&g, &m, q, 10.0)]);
            let found = search.route_passing(&g, &m, &src, &dst, &passes).unwrap();
            close(found.weight as f64, plain.weight as f64, "a point on the way");
            assert_eq!(passes.locate(&found.des, &src, &dst)[0], passes.locate(&found.des, &src, &dst)[1]);
            free += 1;
        }
        let q = somewhere(&g, &mut rng);
        let passes = Passes::new(vec![sampled(&g, &m, q, 10.0)]);
        if let Some(found) = search.route_passing(&g, &m, &src, &dst, &passes) {
            assert!(found.weight >= plain.weight * (1.0 - 1e-5));
            assert!(passes.locate(&found.des, &src, &dst)[0].is_some());
            dearer += usize::from(found.weight > plain.weight * 1.001);
        }
    }
    assert!(free > 20 && dearer >= 10, "{free} free, {dearer} dearer");
}

/// A point no stretch passes leaves the search nowhere to go: it finds no
/// route, and says how many points it got past.
#[test]
fn a_point_nothing_passes_stops_the_search_and_says_where() {
    let g = varied_grid(5);
    let m = Metric::cached(&g, Params::builtin("direct", None).unwrap());
    let mut search = Search::new(&g);
    let (src, dst) = (at(&g, 0, 0.5), at(&g, 4, 0.5));
    assert!(search.route(&g, &m, &src, &dst).is_some());
    let on = sampled(&g, &m, at(&g, 2, 0.5).point, 20.0);
    let far = sampled(&g, &m, [-89.9, 38.1], 200.0);
    assert!(far.is_empty() && !on.is_empty());
    let passes = Passes::new(vec![on, far]);
    assert!(search.route_passing(&g, &m, &src, &dst, &passes).is_none());
    assert_eq!(search.stages_reached, 1, "past the first point, never the second");
    assert!(!search.gave_up);
}

/// A 15 by 15 grid of quiet streets 40-odd metres apart, every third one
/// bent, with a footway every fifth: 420 stretches, no island.
fn town() -> Graph {
    let nodes: Vec<[i32; 2]> = (0..225).map(|v| [-900_000_000 + (v % 15) * 5000, 380_000_000 + (v / 15) * 5000]).collect();
    let mut n = Network::new(&nodes);
    let mut k = 0;
    for v in 0..225u32 {
        for to in [v + 1, v + 15] {
            if to >= 225 || (to == v + 1 && v % 15 == 14) {
                continue;
            }
            k += 1;
            let s = n.edge(v, to);
            if k % 3 == 0 {
                let (a, b) = (s.shape[0], s.shape[1]);
                s.shape.insert(1, [(a[0] + b[0]) / 2 + 900, (a[1] + b[1]) / 2 - 700]);
            }
            if k % 5 == 0 {
                s.way.road_class = sidewinder_core::kinds::RoadClass::Footway as u8;
            }
        }
    }
    n.build()
}

/// The shares `Snapper::passing` gives are where a stretch's line is
/// within the distance, on its flat measure: every sampled point of a
/// stretch more than a few centimetres inside it is in a share, every one
/// more than a few outside isn't, and so no stretch further off is listed.
#[test]
fn the_stretches_that_pass_a_point_are_those_within_reach() {
    let g = town();
    let snapper = Snapper::new(&g);
    let mut rng = Random(99);
    let mut inside = 0;
    for name in ["walk-direct", "safer"] {
        let m = Metric::cached(&g, Params::builtin(name, None).unwrap());
        for _ in 0..30 {
            let v = degrees(g.node_coord[rng.next(225) as usize]);
            let p = [v[0] + (rng.next(61) as f64 - 30.0) * 1e-5, v[1] + (rng.next(61) as f64 - 30.0) * 1e-5];
            let within = [10.0, 25.0, 60.0][rng.next(3) as usize];
            let listed = snapper.passing(&g, &m, p, within);
            assert!(listed.windows(2).all(|w| w[0].0 < w[1].0), "sorted, once each");
            for e in 0..g.n_edges() as u32 {
                let spans = listed.iter().find(|x| x.0 == e).map(|x| x.1.clone());
                let usable = m.usable(e * 2) || m.usable(e * 2 + 1);
                assert!(usable || spans.is_none(), "{name}: stretch {e} isn't usable");
                for i in 0..=200 {
                    let frac = i as f64 / 200.0;
                    let d = flat(at(&g, e, frac).point, p);
                    let here = spans.as_ref().is_some_and(|s| s.iter().any(|&(a, b)| a - 1e-9 <= frac && frac <= b + 1e-9));
                    if d < within - 0.05 && usable {
                        assert!(here, "{name}: stretch {e} at {frac}: {d} m, within {within}, spans {spans:?}");
                        inside += 1;
                    }
                    if d > within + 0.05 {
                        assert!(!here, "{name}: stretch {e} at {frac}: {d} m, beyond {within}, spans {spans:?}");
                    }
                }
            }
        }
    }
    assert!(inside > 2000, "{inside}");
}

/// A point down a dead end can't be passed without turning back, unless the
/// trip starts or finishes on it: `Pass::through` leaves such stretches
/// out, and the search, with or without them, finds no other way.
#[test]
fn a_dead_end_passes_nothing_unless_the_trip_ends_there() {
    // The town, with a cul-de-sac off its east side: a street 50-odd metres
    // out and a branch 25 m up from its end.
    let mut nodes: Vec<[i32; 2]> = (0..225).map(|v| [-900_000_000 + (v % 15) * 5000, 380_000_000 + (v / 15) * 5000]).collect();
    nodes.extend([
        [-900_000_000 + 14 * 5000 + 6000, 380_000_000 + 7 * 5000],
        [-900_000_000 + 14 * 5000 + 6000, 380_000_000 + 7 * 5000 + 3000],
    ]);
    let mut n = Network::new(&nodes);
    for v in 0..225u32 {
        for to in [v + 1, v + 15] {
            if to < 225 && !(to == v + 1 && v % 15 == 14) {
                n.edge(v, to);
            }
        }
    }
    n.edge(119, 225);
    n.edge(225, 226);
    let g = n.build();
    let branch = g.n_edges() as u32 - 1;
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let snapper = Snapper::new(&g);
    let (src, dst) = (at(&g, 0, 0.5), at(&g, 200, 0.5));
    let mural = at(&g, branch, 0.8).point;
    let pass = Pass::near(&snapper, &g, &m, mural, 15.0);
    assert!(pass.edges().contains(&branch), "{:?}", pass.edges());
    // Across the town: the cul-de-sac's stretches are out, the point can't be passed.
    let through = pass.clone().through(&g, &m, &src, &dst);
    assert!(through.is_empty(), "{:?}", through.edges());
    let mut search = Search::new(&g);
    assert!(search.route_passing(&g, &m, &src, &dst, &Passes::new(vec![pass.clone()])).is_none());
    // A trip that finishes there passes it, on its way in.
    let home = at(&g, branch, 0.95);
    let to_home = pass.clone().through(&g, &m, &src, &home);
    assert!(to_home.edges().contains(&branch));
    let found = search.route_passing(&g, &m, &src, &home, &Passes::new(vec![to_home])).unwrap();
    assert_eq!(found.des.last().unwrap() >> 1, branch);
    // A stretch of the town passes as ever.
    let corner = Pass::near(&snapper, &g, &m, at(&g, 100, 0.5).point, 10.0);
    assert_eq!(corner.clone().through(&g, &m, &src, &dst).edges(), corner.edges());
}
