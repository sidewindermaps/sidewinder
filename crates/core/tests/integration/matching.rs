//! Laying lines onto a small grid of streets (`matching`, #83).
use sidewinder_core::test_support as support;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, Graph},
    kinds::{BUSY, RoadClass},
    matching::{self, Matched},
    search::{Search, SearchControl},
    snap::Snapper,
};

/// A 21 x 21 grid of quiet streets, blocks about 87 m by 89 m, with what
/// `extra` adds.
fn grid(extra: impl FnOnce(&mut support::Network)) -> Graph {
    let nodes: Vec<_> = (0..21)
        .flat_map(|y| (0..21).map(move |x| [-900_000_000 + x * 10000, 380_000_000 + y * 8000]))
        .collect();
    let mut n = support::Network::new(&nodes);
    for y in 0..21 {
        for x in 0..21 {
            let a = y * 21 + x;
            if x < 20 {
                n.edge(a, a + 1);
            }
            if y < 20 {
                n.edge(a, a + 21);
            }
        }
    }
    extra(&mut n);
    n.build()
}

/// A point at grid coordinates (x along, y up, in blocks).
fn at(x: f64, y: f64) -> [f64; 2] {
    [-90.0 + x * 0.001, 38.0 + y * 0.0008]
}

fn calm() -> Params {
    support::unsided(Params::builtin("safer", None).unwrap())
}

fn lay(g: &Graph, line: &[[f64; 2]], refine: bool) -> Matched {
    let m = Metric::lazy(g, calm());
    let snapper = Snapper::new(g);
    let mut search = Search::new(g);
    matching::match_line(g, &m, &snapper, line, &SearchControl::default(), refine.then_some(&mut search)).unwrap()
}

fn length(line: &[[f64; 2]]) -> f64 {
    line.windows(2).map(|w| graph::haversine(w[0], w[1])).sum()
}

#[test]
fn a_line_along_its_streets_is_one_run_on_them() {
    let g = grid(|_| {});
    let line: Vec<_> = (2..=8).map(|x| at(f64::from(x), 5.0)).chain((6..=9).map(|y| at(8.0, f64::from(y)))).collect();
    let out = lay(&g, &line, true);
    assert_eq!(out.runs.len(), 1);
    let run = &out.runs[0];
    assert_eq!((run.from, run.to), (0.0, (line.len() - 1) as f64));
    assert!(
        (run.route.distance - length(&line)).abs() < 1.0,
        "{} m for {} m",
        run.route.distance,
        length(&line)
    );
    assert_eq!(run.route.pieces.iter().filter(|p| p.len > 0.5).count(), 10, "six blocks east, four north");
    assert_eq!(out.sigma, 2.0, "a line on its streets has the least spread");
    assert_eq!(out.refined, 0);
}

#[test]
fn turning_back_mid_street_is_two_joined_runs() {
    let g = grid(|_| {});
    // East along y = 5 to halfway between x = 5 and 6, then back to x = 3.
    let line = [
        at(2.0, 5.0),
        at(3.0, 5.0),
        at(4.0, 5.0),
        at(5.0, 5.0),
        at(5.5, 5.0),
        at(5.0, 5.0),
        at(4.0, 5.0),
        at(3.0, 5.0),
    ];
    let out = lay(&g, &line, true);
    assert_eq!(out.runs.len(), 2, "a route can only turn at a junction");
    let (a, b) = (&out.runs[0], &out.runs[1]);
    assert!(!a.joined && b.joined);
    assert_eq!((a.from, a.to, b.from, b.to), (0.0, 4.0, 4.0, 7.0));
    assert_eq!(a.route.coords.last(), b.route.coords.first(), "the second sets off where the first turned");
    assert!((a.route.distance + b.route.distance - length(&line)).abs() < 1.0);
}

#[test]
fn a_stretch_off_the_streets_is_left_out_between_runs() {
    let g = grid(|_| {});
    // Along the top street, 445 m north off the map and back, then on along it.
    let line = [
        at(2.0, 20.0),
        at(3.0, 20.0),
        at(4.0, 20.0),
        at(5.0, 20.0),
        at(5.0, 25.0),
        at(8.0, 25.0),
        at(8.0, 20.0),
        at(9.0, 20.0),
        at(10.0, 20.0),
    ];
    let out = lay(&g, &line, true);
    assert_eq!(out.runs.len(), 2, "{:?}", out.runs.iter().map(|r| (r.from, r.to)).collect::<Vec<_>>());
    let (a, b) = (&out.runs[0], &out.runs[1]);
    assert!(a.to >= 3.0 && a.to < 3.2, "the first run ends where the line leaves its street: {}", a.to);
    assert!(b.from > 5.8 && b.from <= 6.0, "the second starts where it's back: {}", b.from);
    assert!(!b.joined);
    let matched = a.to_m - a.from_m + b.to_m - b.from_m;
    assert!(matched < 0.6 * length(&line), "{matched} of {} m", length(&line));
}

/// The grid with a busy road beside the quiet street along y = 5, 6 m north
/// of it, joining it at x = 3 and x = 12.
fn grid_with_busy_road() -> Graph {
    grid(|n| {
        let (a, b) = (5 * 21 + 3, 5 * 21 + 12);
        let north = (6.0 / 110_540.0 * 1e7) as i32;
        let (pa, pb) = (n.nodes[a as usize], n.nodes[b as usize]);
        let road = n.edge(a, b);
        road.shape = vec![pa, [pa[0] + 1000, pa[1] + north], [pb[0] - 1000, pb[1] + north], pb];
        road.way.road_class = RoadClass::Primary as u8;
        road.way.level = BUSY;
    })
}

/// A line along the busy road from x = 2 to 13, every 5 m, wandering `by` metres.
fn along_busy_road(by: f64) -> Vec<[f64; 2]> {
    (0..=200)
        .map(|k| {
            let x = 2.0 + f64::from(k) * 0.055;
            let north = if (3.0..=12.0).contains(&x) { 6.0 } else { 0.0 };
            [at(x, 5.0)[0], at(x, 5.0)[1] + (north + by * (f64::from(k) * 0.7).sin()) / 110_540.0]
        })
        .collect()
}

fn busy_metres(g: &Graph, m: &Matched) -> f64 {
    m.runs
        .iter()
        .flat_map(|r| &r.route.pieces)
        .filter(|p| g.way_of(p.de).level == BUSY)
        .map(|p| p.len)
        .sum()
}

#[test]
fn an_exact_line_keeps_to_its_way_and_a_noisy_one_to_the_models() {
    let g = grid_with_busy_road();
    // Exactly on the busy road: that's where it went, whatever Calm prefers.
    let exact = lay(&g, &along_busy_road(0.0), true);
    assert_eq!(exact.sigma, 2.0);
    assert_eq!(exact.runs.len(), 1);
    assert!(busy_metres(&g, &exact) > 700.0, "{} m busy", busy_metres(&g, &exact));
    // Wandering 3 m either way, it can't say which of the two it was on:
    // Calm's own way says.
    let noisy = lay(&g, &along_busy_road(3.0), true);
    assert!(noisy.sigma > 2.0, "{}", noisy.sigma);
    assert_eq!(noisy.runs.len(), 1);
    assert!(busy_metres(&g, &noisy) < 1.0, "{} m busy", busy_metres(&g, &noisy));
    assert!(noisy.runs[0].table.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1));
}

#[test]
fn empty_short_and_lost_lines() {
    let g = grid(|_| {});
    assert!(lay(&g, &[at(3.0, 5.0)], true).runs.is_empty(), "one point");
    assert!(lay(&g, &[at(3.0, 5.0), at(3.0, 5.0)], true).runs.is_empty(), "no length");
    // 12 m, under the shortest run trusted, but the whole line.
    let short = [at(3.0, 5.0), at(3.138, 5.0)];
    let out = lay(&g, &short, true);
    assert_eq!(out.runs.len(), 1);
    assert_eq!((out.runs[0].from, out.runs[0].to), (0.0, 1.0));
    // 30 m in the middle of a block, 40 m from any street.
    let lost = [at(4.4, 5.5), at(4.6, 5.5)];
    assert!(lay(&g, &lost, true).runs.is_empty());
}
