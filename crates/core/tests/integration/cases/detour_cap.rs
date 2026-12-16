use super::support::{at, shortcut_network};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::plan;
use sidewinder_core::search::Search;

fn shortcut_or_round(round: f64) -> sidewinder_core::graph::Graph {
    shortcut_network(round).build()
}

fn calm_distance(g: &sidewinder_core::graph::Graph, cap: f32) -> (f64, f64) {
    let p = Params {
        detour_cap: cap,
        ..Params::builtin("safer", None).unwrap()
    };
    let m = Metric::lazy(g, p);
    let (src, dst) = (at(g, 0, 0.5), at(g, 2, 0.5));
    let (route, _) = plan::capped(&mut Search::new(g), g, &m, &src, &dst, |p| Box::new(Metric::lazy(g, p))).unwrap();
    let direct = Metric::lazy(g, Params::builtin("direct", None).unwrap());
    let d = Search::new(g).route(g, &direct, &src, &dst).unwrap();
    (route.distance, sidewinder_core::route::assemble(g, &direct, &d, &src, &dst).distance)
}

/// A retry that finds nothing, by giving up (the search's limit) or by no
/// way through, leaves the rider Calm's own route, over the cap: never no
/// route (#49). Both end the retry loop the same way.
#[test]
fn a_retry_that_finds_nothing_keeps_calms_own_route() {
    let g = shortcut_or_round(2000.0);
    let p = Params {
        detour_cap: 2.0,
        ..Params::builtin("safer", None).unwrap()
    };
    let m = Metric::lazy(&g, p);
    let (src, dst) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let own = plan::capped(
        &mut Search::new(&g),
        &g,
        &Metric::lazy(
            &g,
            Params {
                detour_cap: 0.0,
                ..m.p.clone()
            },
        ),
        &src,
        &dst,
        |p| Box::new(Metric::lazy(&g, p)),
    )
    .unwrap()
    .0;
    let mut retries = 0;
    let (route, retry) = plan::capped(&mut Search::new(&g), &g, &m, &src, &dst, |p| {
        let mut r = Metric::cached(&g, p.clone());
        if p.rules == "safer" {
            retries += 1;
            r.restrict(|_| false);
        }
        Box::new(r)
    })
    .expect("a route");
    assert_eq!(retries, 1, "the first retry that finds nothing ends the loop");
    assert!(retry.is_none(), "the route is Calm's own, not a retry's");
    assert_eq!(route.distance, own.distance);
}

/// A ladder search that runs out of work leaves the route over the cap, and
/// the route says so; one that finds no way through doesn't.
#[test]
fn a_cap_skipped_for_want_of_work_is_marked() {
    let g = shortcut_or_round(2000.0);
    let m = Metric::lazy(
        &g,
        Params {
            detour_cap: 2.0,
            ..Params::builtin("safer", None).unwrap()
        },
    );
    let (src, dst) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let capped = |starve: bool| {
        let mut own = true;
        let mut search = Search::new(&g);
        let whole = search.control.max_settled;
        plan::capped_with(
            &mut search,
            &g,
            &m,
            &src,
            &dst,
            |p| Box::new(Metric::lazy(&g, p)),
            |s, sm| {
                let first = std::mem::take(&mut own);
                if first {
                    return s.route(&g, sm, &src, &dst);
                }
                if !starve {
                    // No way through: not for want of work.
                    return None;
                }
                s.control.max_settled = 1;
                let found = s.route(&g, sm, &src, &dst);
                s.control.max_settled = whole;
                found
            },
        )
        .unwrap()
        .0
    };
    let starved = capped(true);
    assert!(starved.cap_skipped, "Direct's reference gave up");
    assert!(!capped(false).cap_skipped);
    // With the work it needs, the cap holds: a shorter route, unmarked.
    let (whole, _) = plan::capped(&mut Search::new(&g), &g, &m, &src, &dst, |p| Box::new(Metric::lazy(&g, p))).unwrap();
    assert!(!whole.cap_skipped);
    assert!(whole.distance < starved.distance, "{} m against {} m", whole.distance, starved.distance);
}

#[test]
fn calm_goes_round_a_busy_kilometre_but_not_four_times_as_far() {
    // 1.6 km round a 1 km primary, within twice Direct's: the cap leaves
    // Calm's own route, whichever way it goes.
    let g = shortcut_or_round(300.0);
    let (calm, direct) = calm_distance(&g, 2.0);
    assert!(calm <= 2.0 * direct, "calm {calm}, direct {direct}");
    assert_eq!(calm, calm_distance(&g, 0.0).0, "under the cap, the route is Calm's own");
    // 5 km round it: uncapped Calm still goes round; capped, it fits within
    // twice Direct's distance, on the primary.
    let g = shortcut_or_round(2000.0);
    let (uncapped, direct) = calm_distance(&g, 0.0);
    assert!(uncapped > 4.0 * direct, "uncapped {uncapped}, direct {direct}");
    let (capped, _) = calm_distance(&g, 2.0);
    assert!(capped <= 2.0 * direct, "capped {capped}, direct {direct}");
}

/// Twice Direct is fine across town, not on a day's ride: Calm's limit is
/// 25 km past Direct where twice would allow more (LA > Oceanside, which
/// rode 101 km past Direct inland once the base road closed).
#[test]
fn long_legs_are_limited_to_25_km_past_direct() {
    let calm = Params::builtin("safer", None).unwrap();
    assert_eq!(calm.detour_extra_m, 25_000.0);
    // Across town the ratio decides; on a long leg the absolute limit does.
    assert_eq!(plan::detour_limit(&calm, 9_000.0), 18_000.0);
    assert_eq!(plan::detour_limit(&calm, 25_000.0), 50_000.0);
    assert_eq!(plan::detour_limit(&calm, 156_800.0), 181_800.0);
    // Off means the ratio alone, as before.
    let ratio_only = Params {
        detour_extra_m: 0.0,
        ..calm.clone()
    };
    assert_eq!(plan::detour_limit(&ratio_only, 156_800.0), 313_600.0);
    // Direct and walks don't cap.
    assert_eq!(Params::builtin("direct", None).unwrap().detour_extra_m, 0.0);
    assert_eq!(Params::builtin("walk-chill", None).unwrap().detour_extra_m, 0.0);
}

/// A route far over its limit skips the small steps, which can't close tens
/// of kilometres; a route just over starts at the bottom, keeping more calm.
#[test]
fn far_over_starts_the_ladder_at_1600() {
    let calm = Params::builtin("safer", None).unwrap();
    assert_eq!(plan::detour_steps(&calm, 258_000.0, 181_800.0), [1600.0, 3200.0, 6400.0]);
    assert_eq!(plan::detour_steps(&calm, 91_500.0, 90_200.0), [400.0, 800.0, 1600.0, 3200.0, 6400.0]);
    // Exactly 1.25 times over is not far over.
    assert_eq!(plan::detour_steps(&calm, 125.0, 100.0).len(), 5);
}

// A long bent corridor, with an optional busy shortcut. All lengths come
// from real geometry, including the two partially travelled end stretches.
fn long_corridor(shortcut: bool) -> sidewinder_core::graph::Graph {
    let mut n = super::support::Network::new(&[[-10_000, 0], [0, 0], [5_000_000, 5_000_000], [10_000_000, 0], [10_010_000, 0]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
        n.edge(a, b);
    }
    if shortcut {
        let s = n.edge(1, 3);
        s.way.road_class = sidewinder_core::kinds::RoadClass::Primary as u8;
        s.way.level = sidewinder_core::kinds::BUSY;
        s.way.maxspeed_fwd = 60.0;
        s.way.maxspeed_bwd = 60.0;
    }
    n.build()
}

#[test]
fn no_direct_or_retry_search_when_the_distance_proof_rules_out_the_cap() {
    let g = long_corridor(false);
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    for (a, b) in [(at(&g, 0, 0.25), at(&g, 3, 0.75)), (at(&g, 3, 0.25), at(&g, 0, 0.75))] {
        let own = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        let own = sidewinder_core::route::assemble(&g, &m, &own, &a, &b);
        assert!(own.distance > plan::detour_limit(&m.p, sidewinder_core::graph::haversine(a.point, b.point)));
        let (r, retry) = plan::capped(&mut Search::new(&g), &g, &m, &a, &b, |_| -> Box<Metric> {
            panic!("the cap cannot bind: no Direct or retry metric should be requested")
        })
        .unwrap();
        assert!(retry.is_none());
        assert_eq!(r.distance.to_bits(), own.distance.to_bits());
        assert_eq!(r.weight.to_bits(), own.weight.to_bits());
        assert_eq!(r.coords, own.coords);
        assert!(r.settled > own.settled, "the bounded proof is included in work telemetry");
    }
}

#[test]
fn straight_line_alone_needs_no_proof_or_extra_search() {
    let g = long_corridor(false);
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    let (a, b) = (at(&g, 1, 0.2), at(&g, 1, 0.8));
    let own = Search::new(&g).route(&g, &m, &a, &b).unwrap();
    let (r, _) = plan::capped(&mut Search::new(&g), &g, &m, &a, &b, |_| -> Box<Metric> { panic!("unnecessary search") }).unwrap();
    assert_eq!(r.settled, own.settled);
}

// The pre-optimization planner, kept only as a route-equivalence oracle.
fn original_cap(
    g: &sidewinder_core::graph::Graph,
    m: &Metric,
    a: &sidewinder_core::search::Snap,
    b: &sidewinder_core::search::Snap,
) -> sidewinder_core::route::Route {
    let mut search = Search::new(g);
    let own = search.route(g, m, a, b).unwrap();
    let mut r = sidewinder_core::route::assemble(g, m, &own, a, b);
    if r.distance <= plan::detour_limit(&m.p, sidewinder_core::graph::haversine(a.point, b.point)) {
        return r;
    }
    let direct = Metric::lazy(g, Params::builtin("direct", None).unwrap());
    let d = search.route(g, &direct, a, b).unwrap();
    let d = sidewinder_core::route::assemble(g, &direct, &d, a, b);
    let limit = plan::detour_limit(&m.p, d.distance);
    let mut settled = r.settled + d.settled;
    if r.distance <= limit {
        r.settled = settled;
        return r;
    }
    for influence in plan::detour_steps(&m.p, r.distance, limit) {
        let retry = Metric::lazy(
            g,
            Params {
                distance_influence: influence,
                detour_cap: 0.0,
                tile_leg_weight: m.p.tile_leg_weight.max(m.p.long_leg_weight),
                ..m.p.clone()
            },
        );
        let found = search.route(g, &retry, a, b).unwrap();
        r = sidewinder_core::route::assemble(g, &retry, &found, a, b);
        settled += r.settled;
        r.settled = settled;
        if r.distance <= limit {
            break;
        }
    }
    r
}

#[test]
fn bounded_proof_preserves_binding_and_nonbinding_cap_answers() {
    for shortcut in [false, true] {
        let g = long_corridor(shortcut);
        for extra in [1_000.0, 25_000.0, 50_000.0] {
            let m = Metric::lazy(
                &g,
                Params {
                    detour_extra_m: extra,
                    ..Params::builtin("safer", None).unwrap()
                },
            );
            for (a, b) in [
                (at(&g, 0, 0.1), at(&g, 3, 0.9)),
                (at(&g, 3, 0.1), at(&g, 0, 0.9)),
                (at(&g, 1, 0.2), at(&g, 1, 0.8)),
                (at(&g, 1, 0.2), at(&g, 2, 0.8)),
            ] {
                let expected = original_cap(&g, &m, &a, &b);
                let (got, _) = plan::capped(&mut Search::new(&g), &g, &m, &a, &b, |p| Box::new(Metric::lazy(&g, p))).unwrap();
                assert_eq!(got.coords, expected.coords, "shortcut={shortcut}, extra={extra}");
                assert_eq!(got.distance.to_bits(), expected.distance.to_bits());
                assert_eq!(got.weight.to_bits(), expected.weight.to_bits());
            }
        }
    }
    let g = long_corridor(true);
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    let (a, b) = (at(&g, 0, 0.5), at(&g, 3, 0.5));
    let mut calls = Vec::new();
    let (_, retry) = plan::capped(&mut Search::new(&g), &g, &m, &a, &b, |p| {
        calls.push(p.rules.clone());
        Box::new(Metric::lazy(&g, p))
    })
    .unwrap();
    assert!(retry.is_some(), "a real shortcut still triggers the cap");
    assert_eq!(calls[0], "gh-direct");
}

#[test]
fn large_detours_pay_no_extra_proof_work() {
    let g = shortcut_or_round(2000.0);
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let expected = original_cap(&g, &m, &a, &b);
    // Its work is its searches' alone, whichever rungs the ladder searched.
    let mut searched = 0;
    let (r, _) = plan::capped_with(
        &mut Search::new(&g),
        &g,
        &m,
        &a,
        &b,
        |p| Box::new(Metric::lazy(&g, p)),
        |s, sm| {
            let found = s.route(&g, sm, &a, &b);
            searched += found.as_ref().map_or(0, |f| f.settled);
            found
        },
    )
    .unwrap();
    assert_eq!(r.settled, searched);
    assert_eq!(r.coords, expected.coords);
}

#[test]
fn curved_same_stretch_keeps_the_original_cap_decision() {
    let mut n = super::support::Network::new(&[[0, 0], [10_000_000, 0]]);
    n.edge(0, 1).shape = vec![[0, 0], [5_000_000, 5_000_000], [10_000_000, 0]];
    let g = n.build();
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    let (a, b) = (at(&g, 0, 0.1), at(&g, 0, 0.9));
    let expected = original_cap(&g, &m, &a, &b);
    // Its work is its searches' alone, whichever rungs the ladder searched.
    let mut searched = 0;
    let (r, _) = plan::capped_with(
        &mut Search::new(&g),
        &g,
        &m,
        &a,
        &b,
        |p| Box::new(Metric::lazy(&g, p)),
        |s, sm| {
            let found = s.route(&g, sm, &a, &b);
            searched += found.as_ref().map_or(0, |f| f.settled);
            found
        },
    )
    .unwrap();
    assert_eq!(r.settled, searched);
    assert_eq!(r.coords, expected.coords);
}

// Metres east and north of a point in Missouri, as a fixture's node.
fn metres(x: f64, y: f64) -> [i32; 2] {
    [
        (-90.0e7 + x / (38_f64.to_radians().cos() * 111_320.0) * 1e7).round() as i32,
        (38.0e7 + y / 110_540.0 * 1e7).round() as i32,
    ]
}

// A busy kilometre between two quiet ends, and a way round it at each
// `(height, quiet)`: up `height` metres, along the first `quiet` metres
// quietly and the rest busy, and down. The higher ways ride less of the
// busy road for more distance, so each distance influence has its own.
// Every length is `scale` times as long.
fn ladder_network(arms: &[(f64, f64)], scale: f64) -> sidewinder_core::graph::Graph {
    let at = |x: f64, y: f64| metres(x * scale, y * scale);
    let mut nodes = vec![at(-100.0, 0.0), at(0.0, 0.0), at(1000.0, 0.0), at(1100.0, 0.0)];
    for &(h, q) in arms {
        nodes.extend([at(0.0, h), at(q, h), at(1000.0, h)]);
    }
    let mut n = super::support::Network::new(&nodes);
    let busy = |s: &mut super::support::Street| {
        s.way.road_class = sidewinder_core::kinds::RoadClass::Primary as u8;
        s.way.level = sidewinder_core::kinds::BUSY;
        s.way.maxspeed_fwd = 60.0;
        s.way.maxspeed_bwd = 60.0;
    };
    n.edge(0, 1);
    busy(n.edge(1, 2));
    n.edge(2, 3);
    for j in 0..arms.len() as u32 {
        let (p, m, q) = (4 + 3 * j, 5 + 3 * j, 6 + 3 * j);
        n.edge(1, p);
        n.edge(p, m);
        busy(n.edge(m, q));
        n.edge(q, 2);
    }
    n.build()
}

// Ways round each, of the fixture's: between them, the ladder's rungs from
// 400 to 6400 each fit some cap, climbing near the limit, bisecting further.
const ARMS: [&[(f64, f64)]; 3] = [
    &[(200.0, 200.0), (400.0, 400.0), (600.0, 600.0), (800.0, 800.0), (1000.0, 1000.0)],
    &[(100.0, 300.0), (300.0, 500.0), (500.0, 700.0), (900.0, 900.0), (1500.0, 1000.0)],
    &[(150.0, 500.0), (300.0, 800.0), (600.0, 950.0), (1200.0, 1000.0)],
];

fn ladder_model(g: &sidewinder_core::graph::Graph, cap: f32) -> Metric<'_> {
    Metric::lazy(
        g,
        Params {
            detour_cap: cap,
            detour_extra_m: 0.0,
            ..Params::builtin("safer", None).unwrap()
        },
    )
}

// A capped leg's route, its retry's distance influence, and the retries'
// distance influences in the order they were searched.
fn capped_tried<'g>(
    g: &'g sidewinder_core::graph::Graph,
    m: &Metric<'g>,
    a: &sidewinder_core::search::Snap,
    b: &sidewinder_core::search::Snap,
    mut starve: impl FnMut(f32) -> bool,
) -> (sidewinder_core::route::Route, Option<f32>, Vec<f32>) {
    let mut searches = 0;
    let mut tried = Vec::new();
    let mut search = Search::new(g);
    let whole = search.control.max_settled;
    let (r, retry) = plan::capped_with(
        &mut search,
        g,
        m,
        a,
        b,
        |p| Box::new(Metric::lazy(g, p)),
        |s, sm| {
            searches += 1;
            // The model's own search, then Direct's reference, then retries.
            if searches > 2 {
                tried.push(sm.p.distance_influence);
                if starve(sm.p.distance_influence) {
                    s.control.max_settled = 1;
                    let found = s.route(g, sm, a, b);
                    s.control.max_settled = whole;
                    return found;
                }
            }
            s.route(g, sm, a, b)
        },
    )
    .unwrap();
    (r, retry.map(|rm| rm.p.distance_influence), tried)
}

// The ladder as it was first climbed, rung by rung from the bottom: the
// route, the rung taken, and how many retries it searched.
fn climbed(
    g: &sidewinder_core::graph::Graph,
    m: &Metric,
    a: &sidewinder_core::search::Snap,
    b: &sidewinder_core::search::Snap,
) -> (sidewinder_core::route::Route, Option<f32>, usize) {
    let mut search = Search::new(g);
    let own = search.route(g, m, a, b).unwrap();
    let r = sidewinder_core::route::assemble(g, m, &own, a, b);
    let direct = Metric::lazy(g, Params::builtin("direct", None).unwrap());
    let d = search.route(g, &direct, a, b).unwrap();
    let limit = plan::detour_limit(&m.p, sidewinder_core::route::assemble(g, &direct, &d, a, b).distance);
    if r.distance <= limit {
        return (r, None, 0);
    }
    let mut best = (r, None, 0);
    for influence in plan::detour_steps(&m.p, best.0.distance, limit) {
        let rm = Metric::lazy(
            g,
            Params {
                distance_influence: influence,
                detour_cap: 0.0,
                tile_leg_weight: m.p.tile_leg_weight.max(m.p.long_leg_weight),
                ..m.p.clone()
            },
        );
        let found = search.route(g, &rm, a, b).unwrap();
        best = (sidewinder_core::route::assemble(g, &rm, &found, a, b), Some(influence), best.2 + 1);
        if best.0.distance <= limit {
            break;
        }
    }
    best
}

/// Bisecting the detour cap's ladder (#268) takes the very rung climbing
/// it would, route for route, and on a leg far over its limit searches
/// fewer rungs: an exact search's route runs no longer as its distance
/// influence rises. Near the limit it still climbs from the bottom.
#[test]
fn bisecting_the_ladder_takes_the_rung_climbing_would() {
    let (mut bisected, mut climbed_too) = (0, 0);
    let mut taken = std::collections::BTreeSet::new();
    for arms in ARMS {
        let g = ladder_network(arms, 1.0);
        let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
        // From a cap nothing fits (the last rung stands) to one Calm's own route does.
        for cap in [0.9, 1.05, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.8, 2.0, 2.3, 2.6, 3.0] {
            let m = ladder_model(&g, cap);
            let (expected, rung, searched) = climbed(&g, &m, &a, &b);
            let (got, retry, tried) = capped_tried(&g, &m, &a, &b, |_| false);
            assert_eq!(got.coords, expected.coords, "cap {cap}: tried {tried:?}");
            assert_eq!(got.distance.to_bits(), expected.distance.to_bits());
            assert_eq!(got.weight.to_bits(), expected.weight.to_bits());
            assert_eq!(retry, rung, "cap {cap}: tried {tried:?}");
            assert!(!got.cap_skipped);
            // Bisected, at most three of five rungs (two of three);
            // climbed, the very rungs climbing searched.
            if tried.windows(2).any(|w| w[1] < w[0]) || tried.first().is_some_and(|&d| d > 1600.0) {
                bisected += 1;
                assert!(tried.len() <= 3, "cap {cap}: {tried:?}");
            } else {
                assert_eq!(tried.len(), searched, "cap {cap}: {tried:?}");
                climbed_too += usize::from(searched > 0);
            }
            if let Some(d) = rung {
                taken.insert(d as u32);
            }
        }
    }
    assert!(bisected >= 10 && climbed_too >= 2, "{bisected} bisected, {climbed_too} climbed");
    assert_eq!(taken.into_iter().collect::<Vec<_>>(), [400, 1600, 3200, 6400]);
}

/// Far over its limit, the ladder bisects from its middle; within
/// NEAR_OVER of it, it climbs from 400, as most such legs fit low.
#[test]
fn the_ladder_climbs_near_its_limit_and_bisects_far_over() {
    let g = ladder_network(ARMS[2], 1.0);
    let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    // 1.05 times over: 400, 800, then 1600 fits.
    let (_, retry, tried) = capped_tried(&g, &ladder_model(&g, 2.0), &a, &b, |_| false);
    assert_eq!((retry, tried), (Some(1600.0), vec![400.0, 800.0, 1600.0]));
    // 1.17 times over: 1600 fits, then 800 doesn't; climbing searched three.
    let (_, retry, tried) = capped_tried(&g, &ladder_model(&g, 1.8), &a, &b, |_| false);
    assert_eq!((retry, tried), (Some(1600.0), vec![1600.0, 800.0]));
    // Far over (from 1600 up): 3200 doesn't fit, so 1600 is never searched.
    let (_, retry, tried) = capped_tried(&g, &ladder_model(&g, 1.1), &a, &b, |_| false);
    assert_eq!((retry, tried), (Some(6400.0), vec![3200.0, 6400.0]));
}

/// A long leg searched without a hierarchy inflates its bound (weighted
/// A*, #13): its routes needn't shorten as the distance influence rises,
/// so its ladder is still climbed. The same leg searched exactly bisects.
#[test]
fn a_weighted_long_leg_climbs_the_ladder() {
    let g = ladder_network(ARMS[2], 30.0);
    let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let model = |weight| {
        Metric::lazy(
            &g,
            Params {
                long_leg_weight: weight,
                ..ladder_model(&g, 1.8).p
            },
        )
    };
    let weighted = model(1.2);
    assert!(sidewinder_core::graph::haversine(a.point, b.point) > f64::from(weighted.p.long_leg_m));
    let (r, retry, tried) = capped_tried(&g, &weighted, &a, &b, |_| false);
    let (expected, rung, searched) = climbed(&g, &weighted, &a, &b);
    assert_eq!((r.coords, retry), (expected.coords, rung));
    assert_eq!(tried.len(), searched);
    assert!(tried[0] == 400.0 && tried.windows(2).all(|w| w[0] < w[1]), "climbed: {tried:?}");
    let (_, retry, tried) = capped_tried(&g, &model(1.0), &a, &b, |_| false);
    assert_eq!((retry, tried), (Some(1600.0), vec![1600.0, 800.0]), "exact, bisected");
}

/// A bisected ladder whose search runs out of work keeps the lowest rung
/// already found to fit, the cap held; with none, the highest rung tried
/// stands (or Calm's own route), marked `cap_skipped` only for want of work.
#[test]
fn a_bisected_ladder_out_of_work_keeps_what_it_found() {
    let g = ladder_network(ARMS[2], 1.0);
    let (a, b) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    let m = ladder_model(&g, 1.8);
    let (fits, _, _) = capped_tried(&g, &m, &a, &b, |_| false);
    // 1600 fits, then 800 runs out: 1600's route stands, the cap held.
    let (r, retry, tried) = capped_tried(&g, &m, &a, &b, |d| d == 800.0);
    assert_eq!((retry, tried), (Some(1600.0), vec![1600.0, 800.0]));
    assert_eq!(r.coords, fits.coords);
    assert!(!r.cap_skipped);
    // The first rung runs out: Calm's own route, over the cap.
    let (own, _, _) = capped_tried(&g, &ladder_model(&g, 0.0), &a, &b, |_| false);
    let (r, retry, tried) = capped_tried(&g, &m, &a, &b, |d| d == 1600.0);
    assert_eq!((retry, tried), (None, vec![1600.0]));
    assert_eq!(r.coords, own.coords);
    assert!(r.cap_skipped);
    // 3200 doesn't fit, then 6400 runs out: 3200's route, over the cap.
    let m = ladder_model(&g, 1.1);
    let (r, retry, tried) = capped_tried(&g, &m, &a, &b, |d| d == 6400.0);
    assert_eq!((retry, tried), (Some(3200.0), vec![3200.0, 6400.0]));
    assert!(r.cap_skipped);
    assert!(r.distance > plan::detour_limit(&m.p, 1099.0));
}
