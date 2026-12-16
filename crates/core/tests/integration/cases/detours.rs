use super::support::{Network, at, close, plain, reference, unsided};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph;
use sidewinder_core::search::{Snap, Tree};

#[test]
fn detours_on_a_one_way_loop_match_point_to_point_routes() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [1000, 1000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 0)] {
        n.edge(a, b).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let src = at(&g, 0, 0.6);
    let dst = at(&g, 0, 0.3);
    let mut forward = Tree::new(&g);
    let mut backward = Tree::new(&g);
    forward.forward(&g, &m, &src, dst.point, 10000.0);
    backward.backward(&g, &m, &dst, src.point, 10000.0);
    for e in 0..3 {
        for f in [0.0, 0.1, 0.3, 0.5, 0.6, 0.7, 1.0] {
            let candidate = at(&g, e, f);
            let to = reference(&g, &m, &src, &candidate).unwrap();
            let from = reference(&g, &m, &candidate, &dst).unwrap();
            let actual_to = forward.to_point(&g, &m, &candidate).expect("reachable stop");
            let actual_from = backward.from_point(&g, &m, &candidate).expect("a way back from the stop");
            close(actual_to.0 as f64, to, "forward detour");
            close(actual_from.0 as f64, from, "backward detour");
            // This fixture has no turn costs and rides at 5 m/s, so time
            // and distance also have independent, unambiguous answers.
            close(actual_to.1 as f64, to * 5.0, "forward distance");
            close(actual_from.1 as f64, from * 5.0, "backward distance");
            close(actual_to.2 as f64, to, "forward time");
            close(actual_from.2 as f64, from, "backward time");
        }
    }
}

#[test]
fn reused_detour_trees_match_reference_across_profiles() {
    use sidewinder_core::cost::Params;
    for seed in 1..=8 {
        let g = super::varied_grid(seed);
        let mut forward = Tree::new(&g);
        let mut backward = Tree::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            let m = Metric::lazy(&g, unsided(Params::builtin(name, None).unwrap()));
            for (start, end) in [(0, 0), (0, 12), (23, 2), (24, 0)] {
                let src = at(&g, start, 0.6);
                let dst = at(&g, end, 0.3);
                forward.forward(&g, &m, &src, dst.point, 100000.0);
                backward.backward(&g, &m, &dst, src.point, 100000.0);
                for e in 0..g.n_edges() as u32 {
                    let candidate = at(&g, e, 0.7);
                    for (actual, expected) in [
                        (forward.to_point(&g, &m, &candidate), reference(&g, &m, &src, &candidate)),
                        (backward.from_point(&g, &m, &candidate), reference(&g, &m, &candidate, &dst)),
                    ] {
                        let context = format!("detour seed {seed} {name} {start} -> {e} -> {end}");
                        assert_eq!(actual.is_some(), expected.is_some(), "{context}");
                        if let (Some(actual), Some(expected)) = (actual, expected) {
                            close(actual.0 as f64, expected, &context);
                            assert!(actual.1 >= 0.0 && actual.2 >= 0.0);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn time_bounded_trees_match_unbounded_trees() {
    use sidewinder_core::cost::Params;
    for seed in 1..=4 {
        let g = super::varied_grid(seed);
        let mut bounded = Tree::new(&g);
        let mut full = Tree::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            let m = Metric::lazy(&g, unsided(Params::builtin(name, None).unwrap()));
            for start in [0, 12, 23] {
                let src = at(&g, start, 0.6);
                full.forward(&g, &m, &src, src.point, f32::INFINITY);
                for seconds in [0.0, 2.0, 10.0, 50.0, 200.0] {
                    bounded.forward_time(&g, &m, &src, seconds);
                    for e in 0..g.n_edges() as u32 {
                        for fraction in [0.0, 0.3, 0.6, 1.0] {
                            let dst = at(&g, e, fraction);
                            let actual = bounded.to_point(&g, &m, &dst).filter(|r| r.2 <= seconds);
                            let expected = full.to_point(&g, &m, &dst).filter(|r| r.2 <= seconds);
                            assert_eq!(actual, expected, "seed {seed} {name} {start} -> {e}:{fraction} in {seconds} s");
                        }
                    }
                    assert!(bounded.settled <= full.settled);
                }
            }
        }
    }
}

#[test]
fn reach_covers_costly_partial_streets_and_zero_length_connectors() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [1000, 0], [100_000, 0], [200_000, 0]]);
    n.edge(0, 1);
    n.edge(1, 2); // No travel time, but it can still have a turn cost.
    n.edge(2, 3).way.bike_priority = 0.001;
    n.edge(3, 4);
    let g = n.build();
    let mut p = plain();
    p.turns = true;
    p.right = 1000.0;
    p.left = 1000.0;
    let m = Metric::cached(&g, p);
    let src = at(&g, 0, 0.9);
    let dst = at(&g, 2, 0.001);
    let mut tree = Tree::new(&g);
    tree.forward_time(&g, &m, &src, 1.0);
    let found = tree.to_point(&g, &m, &dst).unwrap();
    assert!(found.2 <= 1.0 && found.0 > 3.0);
    close(f64::from(found.0), reference(&g, &m, &src, &dst).unwrap(), "costly partial street");
    assert!(tree.settled < g.n_edges() * 2, "the bound stops before exploring everything");
}

#[test]
fn reach_keeps_a_cheaper_route_even_when_it_takes_too_long() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [1000, 10000], [3000, 0]]);
    n.edge(0, 1);
    n.edge(1, 2).way.bike_priority = 0.01; // Short, but the rider strongly avoids it.
    n.edge(1, 3);
    n.edge(3, 2);
    n.edge(2, 4);
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let src = at(&g, 0, 0.9);
    let dst = at(&g, 4, 0.1);
    let mut tree = Tree::new(&g);
    tree.forward_time(&g, &m, &src, 10.0);
    let found = tree.to_point(&g, &m, &dst).unwrap();
    close(f64::from(found.0), reference(&g, &m, &src, &dst).unwrap(), "preferred slow route");
    assert!(found.2 > 10.0, "reach must return null, not the fast route the rider avoids");
}

#[test]
fn reach_targets_match_the_time_bounded_tree_across_profiles() {
    use sidewinder_core::cost::Params;
    for seed in 1..=3 {
        let g = super::varied_grid(seed);
        let mut full = Tree::new(&g);
        let mut targeted = Tree::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            let m = Metric::lazy(&g, unsided(Params::builtin(name, None).unwrap()));
            for start in [0, 12] {
                let src = at(&g, start, 0.6);
                for seconds in [0.0, 5.0, 20.0, 1000.0] {
                    full.forward_time(&g, &m, &src, seconds);
                    for e in (0..g.n_edges() as u32).step_by(3) {
                        let targets = [at(&g, e, 0.2), at(&g, e, 0.9)];
                        targeted.forward_time_to(&g, &m, &src, seconds, &targets);
                        for dst in &targets {
                            let actual = targeted.to_point(&g, &m, dst).filter(|r| r.2 <= seconds);
                            let expected = full.to_point(&g, &m, dst).filter(|r| r.2 <= seconds);
                            let context = format!("seed {seed} {name} {start} -> {e}:{} in {seconds} s", dst.frac);
                            assert_eq!(actual.is_some(), expected.is_some(), "{context}");
                            if let (Some(a), Some(b)) = (actual, expected) {
                                for (a, b) in [(a.0, b.0), (a.1, b.1), (a.2, b.2)] {
                                    close(f64::from(a), f64::from(b), &context);
                                }
                            }
                        }
                        assert!(targeted.settled <= full.settled);
                    }
                }
            }
        }
    }
}

#[test]
fn reach_targets_stop_early_and_keep_the_time_cap() {
    let mut n = Network::new(&(0..101).map(|i| [i * 1000, 0]).collect::<Vec<_>>());
    for i in 0..100 {
        n.edge(i, i + 1).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let src = at(&g, 0, 0.5);
    let dst = at(&g, 2, 0.5);
    let mut tree = Tree::new(&g);
    tree.forward_time_to(&g, &m, &src, 1000.0, &[dst, dst]);
    assert_eq!(tree.settled, 3, "duplicates and unusable reverse directions don't delay the answer");
    close(
        f64::from(tree.to_point(&g, &m, &dst).unwrap().0),
        reference(&g, &m, &src, &dst).unwrap(),
        "near target",
    );
    let mut full = Tree::new(&g);
    full.forward_time(&g, &m, &src, 2.0);
    tree.forward_time_to(&g, &m, &src, 2.0, &[at(&g, 99, 0.5)]);
    assert_eq!(tree.settled, full.settled, "a far target stops at the time bound");
    tree.forward_time_to(&g, &m, &src, 1000.0, &[]);
    assert_eq!(tree.settled, 0, "no snapped targets need no search");
    assert!(tree.to_point(&g, &m, &dst).is_none(), "pooled state was reset");
}

#[test]
fn reach_targets_behind_the_start_still_take_the_one_way_loop() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [1000, 1000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 0)] {
        n.edge(a, b).way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_ROUNDABOUT;
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let src = at(&g, 0, 0.8);
    let dst = at(&g, 0, 0.2);
    let mut tree = Tree::new(&g);
    tree.forward_time_to(&g, &m, &src, 100.0, &[dst]);
    close(
        f64::from(tree.to_point(&g, &m, &dst).unwrap().0),
        reference(&g, &m, &src, &dst).unwrap(),
        "loop to the start street",
    );
}

/// Every point a reach tree can be asked about, on every stretch.
/// The trees to and from transit stops (#102): every point whose cheapest
/// route is in time gets that route, both ways, as the whole tree has it; a
/// point it reaches in time otherwise is on a pricier route, never a cheaper
/// one; and it does no more work than the whole tree.
#[test]
fn within_trees_keep_every_cheapest_route_in_time() {
    use sidewinder_core::cost::Params;
    let mut pricier = 0;
    for seed in 1..=4 {
        let g = super::varied_grid(seed);
        let mut within = Tree::new(&g);
        let mut full = Tree::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            let m = Metric::lazy(&g, unsided(Params::builtin(name, None).unwrap()));
            for start in [0, 12, 23] {
                let end = at(&g, start, 0.6);
                for forward in [true, false] {
                    if forward {
                        full.forward(&g, &m, &end, end.point, f32::INFINITY);
                    } else {
                        full.backward(&g, &m, &end, end.point, f32::INFINITY);
                    }
                    for seconds in [0.0, 2.0, 10.0, 50.0, 200.0] {
                        if forward {
                            within.forward_within(&g, &m, &end, seconds, usize::MAX);
                        } else {
                            within.backward_within(&g, &m, &end, seconds, usize::MAX);
                        }
                        for dst in all_points(&g) {
                            let read = |t: &Tree| if forward { t.to_point(&g, &m, &dst) } else { t.from_point(&g, &m, &dst) };
                            let actual = read(&within).filter(|r| r.2 <= seconds);
                            let expected = read(&full).filter(|r| r.2 <= seconds);
                            let context = format!("seed {seed} {name} {start} forward {forward} {:?} in {seconds} s", dst.point);
                            match (expected, actual) {
                                (Some(e), a) => assert_eq!(a, Some(e), "{context}"),
                                (None, Some(a)) => {
                                    let whole = read(&full).expect("reached");
                                    assert!(a.0 >= whole.0, "{context}: {a:?} cheaper than {whole:?}");
                                    pricier += 1;
                                }
                                (None, None) => {}
                            }
                        }
                        assert!(within.settled <= full.settled, "seed {seed} {name} {start} forward {forward} in {seconds} s");
                    }
                }
            }
        }
    }
    eprintln!("{pricier} points in time only on a pricier route");
}

fn all_points(g: &graph::Graph) -> Vec<Snap> {
    (0..g.n_edges() as u32).flat_map(|e| [0.0, 0.3, 0.6, 1.0].map(|f| at(g, e, f))).collect()
}

/// The search as it was before it could pause: every target's streets
/// pending, stopping at the time bound otherwise.
fn unpaused(tree: &mut Tree, g: &graph::Graph, m: &Metric, src: &Snap, seconds: f32, targets: &[Snap]) {
    tree.forward_time_reach(g, m, src, seconds, &[], targets);
    tree.resume(g, m);
}

/// A reach search pauses once its near points are final: their answers are
/// exactly the whole search's (cost, metres and seconds), and `resume` ends
/// where the search would have ended without pausing, every answer the same.
#[test]
fn reach_pauses_with_final_answers_and_resumes_to_the_same_tree() {
    use sidewinder_core::cost::Params;
    for seed in 1..=3 {
        let g = super::varied_grid(seed);
        let points = all_points(&g);
        let (mut complete, mut paused, mut whole) = (Tree::new(&g), Tree::new(&g), Tree::new(&g));
        let n = g.n_edges() as u32;
        let (mut pauses, mut early) = (0, 0);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            for sides in [false, true] {
                let mut p = Params::builtin(name, None).unwrap();
                if !p.foot && sides {
                    continue;
                }
                p.sides = sides;
                let m = Metric::lazy(&g, p);
                for start in [0, 12] {
                    let src = at(&g, start, 0.6);
                    complete.forward(&g, &m, &src, src.point, f32::INFINITY);
                    for seconds in [0.0, 5.0, 20.0, 1000.0] {
                        for e in (0..n).step_by(4) {
                            let near = [at(&g, e, 0.2), at(&g, (e + 7) % n, 0.9)];
                            let far = [at(&g, (e + 3) % n, 0.5)];
                            let context = format!("seed {seed} {name} sides {sides} {start} -> {e} in {seconds} s");
                            let stopped_early = paused.forward_time_reach(&g, &m, &src, seconds, &near, &far);
                            pauses += usize::from(stopped_early);
                            for dst in &near {
                                // Paused, every near answer is final; otherwise
                                // the search ran to its bound, final in time.
                                let (a, b) = (paused.to_point(&g, &m, dst), complete.to_point(&g, &m, dst));
                                if stopped_early {
                                    assert_eq!(a, b, "{context}: near {}", dst.edge);
                                } else {
                                    assert_eq!(a.filter(|r| r.2 <= seconds), b.filter(|r| r.2 <= seconds), "{context}: near {}", dst.edge);
                                }
                            }
                            let all: Vec<_> = near.iter().chain(&far).copied().collect();
                            unpaused(&mut whole, &g, &m, &src, seconds, &all);
                            assert!(paused.settled <= whole.settled, "{context}");
                            early += usize::from(paused.settled < whole.settled);
                            paused.resume(&g, &m);
                            assert_eq!(paused.settled, whole.settled, "{context}: resumed (paused {stopped_early})");
                            for dst in &points {
                                assert_eq!(
                                    paused.to_point(&g, &m, dst),
                                    whole.to_point(&g, &m, dst),
                                    "{context}: {}:{}",
                                    dst.edge,
                                    dst.frac
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(pauses > 20 && early > 10, "seed {seed}: the pause was tried ({pauses} pauses, {early} early)");
    }
}

/// A point partway along a street the rider strongly avoids is final once
/// both ways onto the street are: the search needn't price the street's far
/// end, which costs more than everything else here put together.
#[test]
fn reach_points_partway_along_costly_streets_are_final_early() {
    let mut nodes: Vec<[i32; 2]> = vec![[0, 0], [1000, 0], [101_000, 0]];
    // A town behind the start, cheaper to cover than the costly street.
    nodes.extend((0..5000).map(|k| [-1000 * (k + 1), 0]));
    let mut n = Network::new(&nodes);
    n.edge(0, 1);
    n.edge(1, 2).way.bike_priority = 0.001;
    n.edge(0, 3);
    for k in 3..5002 {
        n.edge(k, k + 1);
    }
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let src = at(&g, 0, 0.5);
    let dst = at(&g, 1, 0.001);
    let mut tree = Tree::new(&g);
    tree.forward_time_to(&g, &m, &src, 1e6, &[dst]);
    let found = tree.to_point(&g, &m, &dst).unwrap();
    close(f64::from(found.0), reference(&g, &m, &src, &dst).unwrap(), "costly street, near its start");
    let mut whole = Tree::new(&g);
    unpaused(&mut whole, &g, &m, &src, 1e6, &[dst]);
    assert_eq!(whole.to_point(&g, &m, &dst), Some(found));
    assert!(tree.settled * 10 < whole.settled, "{} vs {}", tree.settled, whole.settled);
}

/// Points that can't be in time don't hold the search up: with only those,
/// it doesn't settle anything, and `resume` still finds what it would have.
#[test]
fn reach_with_only_far_points_pauses_at_once() {
    let g = super::varied_grid(2);
    let m = Metric::lazy(&g, unsided(sidewinder_core::cost::Params::builtin("safer", None).unwrap()));
    let src = at(&g, 0, 0.6);
    let far = [at(&g, 9, 0.5), at(&g, 20, 0.1)];
    let mut tree = Tree::new(&g);
    assert!(tree.forward_time_reach(&g, &m, &src, 50.0, &[], &far));
    assert_eq!(tree.settled, 0);
    let mut whole = Tree::new(&g);
    unpaused(&mut whole, &g, &m, &src, 50.0, &far);
    tree.resume(&g, &m);
    assert_eq!(tree.settled, whole.settled);
    for dst in &far {
        assert_eq!(tree.to_point(&g, &m, dst), whole.to_point(&g, &m, dst));
    }
}

/// An isochrone is drawn from the tree's own answers: a point timed exactly
/// has the seconds `to_point` gives it on the whole tree; any other, if its
/// route is in time, a time no later than the route's. So no point the route
/// reaches in time gets a time past the bound, however low the cost cap or
/// the budget. Uncapped, every point in time is exact.
#[test]
fn isochrone_points_are_the_trees_own_answers_or_earlier() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::geo::{haversine, to_deg};
    const STEP: f64 = 7.0;
    let (mut exact, mut bounded) = (0usize, 0usize);
    for seed in 1..=3 {
        let g = super::varied_grid(seed);
        // Each stretch's samples, as timed_streets spaces them.
        let samples: Vec<usize> = (0..g.n_edges())
            .map(|e| {
                let pts: Vec<[f64; 2]> = g.edge_points(e).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
                let total: f64 = pts.windows(2).map(|w| haversine(w[0], w[1])).sum();
                (total / STEP).ceil().max(1.0) as usize
            })
            .collect();
        let (mut complete, mut capped) = (Tree::new(&g), Tree::new(&g));
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            for sides in [false, true] {
                let mut p = Params::builtin(name, None).unwrap();
                if !p.foot && sides {
                    continue;
                }
                p.sides = sides;
                let top = if p.foot { 15.0 / 3.6 } else { 30.0 / 3.6 };
                let m = Metric::lazy(&g, p);
                for start in [0, 12] {
                    let src = at(&g, start, 0.6);
                    complete.forward(&g, &m, &src, src.point, f32::INFINITY);
                    for seconds in [5.0, 20.0, 60.0, 1000.0] {
                        for (factor, budget) in [
                            (f32::INFINITY, usize::MAX),
                            (3.0, usize::MAX),
                            (1.0, usize::MAX),
                            (0.1, usize::MAX),
                            (f32::INFINITY, 40),
                        ] {
                            let context = format!("seed {seed} {name} sides {sides} from {start} in {seconds} s, cap {factor}, budget {budget}");
                            capped.forward_time_capped(&g, &m, &src, seconds, factor, budget);
                            let finished = capped.finished();
                            let mut seen = std::collections::HashMap::new();
                            let how = sidewinder_core::search::Sampling {
                                seconds,
                                step: STEP,
                                top_speed: top,
                                margin: 100.0,
                            };
                            capped
                                .timed_streets(
                                    &g,
                                    &m,
                                    &src,
                                    how,
                                    None,
                                    |e, timed| {
                                        for t in timed {
                                            seen.insert((e, (t.frac * samples[e as usize] as f64).round() as usize), *t);
                                        }
                                    },
                                    |_| {},
                                )
                                .unwrap();
                            for (&(e, k), t) in &seen {
                                let whole = complete.to_point(&g, &m, &at(&g, e, k as f64 / samples[e as usize] as f64));
                                let whole_time = whole.map_or(f32::INFINITY, |w| w.2);
                                if t.exact {
                                    exact += 1;
                                    assert!((whole_time - t.time).abs() < 1e-2, "{context}: {e}/{k} {t:?} vs {whole:?}");
                                } else {
                                    bounded += 1;
                                    assert!(
                                        factor < f32::INFINITY || budget < usize::MAX || whole_time > seconds - 1e-3,
                                        "{context}: uncapped, {e}/{k} in time is final"
                                    );
                                    assert!(
                                        !finished || t.time > seconds,
                                        "{context}: run to its end, yet {e}/{k} is shaded on a bound {t:?}"
                                    );
                                    assert!(
                                        t.time <= whole_time + 1e-2 || whole_time > seconds,
                                        "{context}: {e}/{k} bound {t:?} after {whole:?}"
                                    );
                                }
                            }
                            for e in 0..g.n_edges() as u32 {
                                if g.way_of(e * 2).has(graph::W_FERRY) {
                                    continue;
                                }
                                for k in 0..=samples[e as usize] {
                                    let whole = complete.to_point(&g, &m, &at(&g, e, k as f64 / samples[e as usize] as f64));
                                    if whole.is_some_and(|w| w.2 < seconds - 1e-3) {
                                        let t = seen.get(&(e, k));
                                        assert!(t.is_some_and(|t| t.time <= seconds), "{context}: {e}/{k} {whole:?} in time but {t:?}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(exact > 1000 && bounded > 100, "{exact} exact, {bounded} bounded");
}
