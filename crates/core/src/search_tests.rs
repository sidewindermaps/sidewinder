use super::*;
use crate::cost::Params;
use crate::kinds::{N_BLOCKS_BIKE, N_BLOCKS_FOOT, N_TURN_BAN, N_VIA_BAN};
use crate::test_support::{Network, at};

#[test]
fn batched_tree_matches_scalar_turns_bit_for_bit() {
    let mut net = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [1000, 1000], [2000, 1000], [2000, -1000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (1, 4), (4, 5), (5, 2), (2, 6)] {
        net.edge(a, b);
    }
    net.flags[1] |= N_TURN_BAN;
    net.flags[5] |= N_BLOCKS_BIKE;
    net.flags[6] |= N_BLOCKS_FOOT;
    let mut g = net.build();
    g.turn_bans = &[[0, 6]];
    let ex = crate::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in ex.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
    for model in [
        "safer",
        "direct",
        "explore",
        "scofflaw",
        "bike-blank",
        "walk-direct",
        "walk-chill",
        "walk-blank",
    ] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        let mut batch = Tree::new(&g);
        let mut scalar = Tree::new(&g);
        // All sources and partial-edge directions, repeated on reused pages.
        // The dead ends force U-turns; foot ignores both kinds of turn bans.
        for edge in 0..g.n_edges() as u32 {
            let src = at(&g, edge, 0.37);
            for mode in 0..4 {
                let bound = || match mode {
                    0 => ForwardBound::Trip { goal: g.coord(3), cost: 500.0 },
                    1 => ForwardBound::Time(0.0),
                    _ => ForwardBound::Time(180.0),
                };
                let pending = || (mode == 3).then(|| HashSet::from([4, 5]));
                batch.forward_bounded(
                    &g,
                    &m,
                    &src,
                    ForwardSpec {
                        bound: bound(),
                        pending: pending(),
                        early: None,
                        cap: Cap::NONE,
                        pot_target: None,
                    },
                );
                if m.p.foot {
                    scalar.scalar_forward::<false>(&g, &m, &src, bound(), pending());
                } else {
                    scalar.scalar_forward::<true>(&g, &m, &src, bound(), pending());
                }
                assert_eq!(batch.result(), scalar.result());
                assert_eq!(batch.settled, scalar.settled);
                for state in 0..(g.n_edges() * 2 + g.via_states.len()) as u32 {
                    let bits = |(c, l, t): (f32, f32, f32)| [c.to_bits(), l.to_bits(), t.to_bits()];
                    assert_eq!(
                        bits(batch.state.get(state)),
                        bits(scalar.state.get(state)),
                        "{model} source {edge} bound {mode} state {state}"
                    );
                }
                for target in 0..g.n_edges() as u32 {
                    let dst = at(&g, target, 0.61);
                    let bits = |v: Option<(f32, f32, f32)>| v.map(|(c, l, t)| [c.to_bits(), l.to_bits(), t.to_bits()]);
                    assert_eq!(bits(batch.to_point(&g, &m, &dst)), bits(scalar.to_point(&g, &m, &dst)));
                }
            }
        }
    }
}

#[test]
fn page_reset_limit_is_bytes_for_both_state_sizes() {
    fn check<T: Copy>(empty: T) {
        let count = MAX_BYTES_KEPT / (PAGE * std::mem::size_of::<T>());
        let mut pages = Pages::new((count + 1) * PAGE, empty);
        pages.reset();
        for p in 0..count {
            pages.set((p * PAGE) as u32, empty);
        }
        pages.reset();
        assert_eq!(pages.held, count);
        pages.set((count * PAGE) as u32, empty);
        assert!(pages.bytes() > MAX_BYTES_KEPT);
        pages.reset();
        assert_eq!(pages.bytes(), 0);
        pages.set(0, empty);
        assert_eq!(pages.held, 1);
    }
    check((INF, NONE));
    check((INF, 0.0, 0.0));
}

#[test]
fn pool_trim_counts_heap_capacity_and_keeps_small_allocations() {
    let mut g = Network::new(&[[0, 0], [1000, 0], [2000, 0]]);
    g.edge(0, 1);
    g.edge(1, 2);
    let g = g.build();
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let src = at(&g, 0, 0.2);
    let dst = at(&g, 1, 0.8);
    let mut search = Search::new(&g);
    search.route(&g, &m, &src, &dst).unwrap();
    let page = search.state.slots[0].data.as_ref().unwrap().as_ptr();
    let heap = search.heap.capacity();
    let turns = search.turns.as_ptr();
    for _ in 0..10 {
        search.trim();
        search.route(&g, &m, &src, &dst).unwrap();
        assert_eq!(search.state.slots[0].data.as_ref().unwrap().as_ptr(), page);
        assert_eq!(search.heap.capacity(), heap);
        assert_eq!(search.turns.as_ptr(), turns);
    }
    search.heap.reserve(MAX_BYTES_KEPT / std::mem::size_of::<Item>() + 1);
    search.heap.clear();
    assert!(search.bytes() > MAX_BYTES_KEPT); // capacity, not length
    search.trim();
    assert_eq!(search.bytes(), 0);
    search.route(&g, &m, &src, &dst).unwrap();

    let mut tree = Tree::new(&g);
    tree.forward_time(&g, &m, &src, 1800.0);
    let page = tree.state.cost.slots[0].data.as_ref().unwrap().as_ptr();
    let turns = tree.turns.as_ptr();
    tree.trim();
    tree.forward_time(&g, &m, &src, 1800.0);
    assert_eq!(tree.turns.as_ptr(), turns);
    assert_eq!(tree.state.cost.slots[0].data.as_ref().unwrap().as_ptr(), page);
    let count = MAX_BYTES_KEPT / (PAGE * std::mem::size_of::<(f32, f32, f32)>()) + 1;
    tree.state = TreeState::new(count * PAGE);
    tree.state.reset();
    for p in 0..count {
        tree.state.set((p * PAGE) as u32, (1.0, 2.0, 3.0));
    }
    tree.trim();
    assert_eq!(tree.bytes(), 0);
    assert_eq!(tree.state.get(0).0, INF);
    tree.forward_time(&g, &m, &src, 1800.0);
    assert!(tree.to_point(&g, &m, &dst).is_some());
}

// Reference scalar forward loop: deliberately calls turn per arc and preserves
// the old heap insertion order, so equal-cost alternatives are compared too.
impl Tree {
    fn scalar_forward<const VIA: bool>(&mut self, g: &Graph, m: &Metric, src: &Snap, bound: ForwardBound, mut pending: Option<HashSet<u32>>) {
        let mut limit = match bound {
            ForwardBound::Trip { cost, .. } => cost,
            ForwardBound::Time(_) => 0.0,
        };
        self.state.reset();
        self.settled = 0;
        self.stopped = self.control.stop(0);
        if self.stopped.is_some() {
            return;
        }
        if pending.as_ref().is_some_and(HashSet::is_empty) {
            return;
        }
        let mut heap = Queue::new();
        let el = g.edge_len(src.edge as usize);
        for (de, share) in [(src.edge * 2, 1.0 - src.frac), (src.edge * 2 + 1, src.frac)] {
            if m.usable(de) {
                let d = portion(m.weight(de), share);
                let t = portion(m.seconds(de), share);
                if let ForwardBound::Time(seconds) = bound {
                    limit = limit.max(d * time_share(t, seconds));
                }
                self.state.set(de, (d, portion(el, share), t));
                heap.push(Item { key: d, d, de });
            }
        }
        while let Some(Item { key, de, .. }) = heap.pop() {
            if self.control.cancelled.load(AtomicOrdering::Relaxed) {
                self.stopped = Some(SearchStopped::Cancelled);
                return;
            }
            if key > limit {
                break;
            }
            if key > self.get(de) {
                continue;
            }
            self.stopped = self.control.stop(self.settled);
            if self.stopped.is_some() {
                return;
            }
            self.settled += 1;
            if let Some(targets) = &mut pending
                && targets.remove(&de)
                && targets.is_empty()
            {
                break;
            }
            let (d, l, t) = self.state.get(de);
            let physical = g.physical::<VIA>(de);
            for &arc in g.out_arcs(g.head(physical)) {
                let w = m.weight(arc);
                if !w.is_finite() {
                    continue;
                }
                let before = d + m.turn(physical, arc);
                let nd = before + w;
                let mut travel_time = None;
                if let ForwardBound::Time(seconds) = bound
                    && t <= seconds
                    && nd.is_finite()
                {
                    // Every in-time route has an in-time prefix. Cover all
                    // of the next street that fits, including its turn cost.
                    // Its far end needn't fit: to_point takes back the rest.
                    let secs = m.seconds(arc);
                    travel_time = Some(secs);
                    limit = limit.max(before + w * time_share(secs, seconds - t));
                }
                let within = match bound {
                    ForwardBound::Trip { goal, .. } => nd + haversine(g.coord(g.head(arc)), goal) as f32 * m.min_per_m * LOWER_BOUND_SCALE <= limit,
                    // Keep these queued: a later in-time prefix may raise
                    // the bound. Cheaper slow paths must still win on cost.
                    ForwardBound::Time(_) => true,
                };
                let next = g.next_state::<VIA>(de, arc);
                if next != NONE && nd < self.get(next) && within {
                    self.state.set(
                        next,
                        (nd, l + g.edge_len((arc >> 1) as usize), t + travel_time.unwrap_or_else(|| m.seconds(arc))),
                    );
                    heap.push(Item { key: nd, d: nd, de: next });
                }
            }
        }
    }
}

#[test]
fn leg_budget_shares_attempts_and_cancellation_but_resets_work() {
    let request = super::SearchControl {
        work: std::sync::Arc::new(super::WorkBudget::new(4)),
        ..super::SearchControl::default()
    };
    for _ in 0..2 {
        let leg = request.for_leg();
        let retry = leg.clone();
        for i in 0..4 {
            assert_eq!(retry.settle(i), None);
        }
        assert_eq!(leg.settle(0), Some(super::SearchStopped::Exhausted));
    }
    assert_eq!(request.work.used(), 8);
    let leg = request.for_leg();
    request.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(leg.settle(0), Some(super::SearchStopped::Cancelled));
}

#[test]
fn a_drives_legs_share_one_allowance_within_the_requests() {
    let request = super::SearchControl::request();
    let drive = request.shared(5);
    let first = request.leg_of(Some(&drive));
    for i in 0..3 {
        assert_eq!(first.settle(i), None);
    }
    // The second leg starts where the first stopped, not afresh.
    let second = request.leg_of(Some(&drive));
    assert_eq!(second.settle(0), None);
    assert_eq!(second.settle(1), None);
    assert_eq!(second.settle(2), Some(super::SearchStopped::Exhausted));
    assert_eq!((request.work.used(), request.work.legs()), (5, 2));
    // Without a shared allowance, a leg is `for_leg`'s.
    let ride = request.leg_of(None);
    assert_eq!(ride.settle(0), None);
    assert_eq!((request.work.used(), request.work.legs()), (6, 3));
    // Each search keeps its own limit too.
    let capped = super::SearchControl {
        max_settled: 2,
        ..request.shared(100)
    };
    assert_eq!(capped.settle(2), Some(super::SearchStopped::Exhausted));
}

#[test]
fn a_work_batch_stops_where_settle_would() {
    use super::SearchStopped::Exhausted;
    // Allowances short of a chunk, a chunk, and past several, each settled
    // through by one batch: every one in it, and not one more.
    for limit in [0, 1, 3, 255, 256, 257, 1000] {
        let request = super::SearchControl::request();
        let leg = request.shared(limit);
        let mut batch = leg.batch();
        for i in 0..limit {
            assert_eq!(batch.settle(i), None, "limit {limit}, settle {i}");
        }
        assert_eq!(batch.settle(limit), Some(Exhausted));
        assert_eq!(batch.settle(limit), Some(Exhausted));
        drop(batch);
        assert_eq!((leg.work.used(), request.work.used()), (limit, limit));
        assert_eq!(leg.settle(0), Some(Exhausted));
    }
    // A search's own cap, ahead of the allowance.
    let capped = super::SearchControl {
        max_settled: 2,
        ..super::SearchControl::request().shared(100)
    };
    let mut batch = capped.batch();
    assert_eq!((batch.settle(0), batch.settle(1), batch.settle(2)), (None, None, Some(Exhausted)));
    drop(batch);
    assert_eq!(capped.work.used(), 2);
}

#[test]
fn a_work_batch_gives_back_what_it_did_not_settle() {
    let request = super::SearchControl::request();
    let drive = request.shared(600);
    // Batches one after another draw on the allowance as `settle` would.
    for (settles, used) in [(3, 3), (300, 303), (0, 303), (297, 600)] {
        let mut batch = drive.batch();
        for i in 0..settles {
            assert_eq!(batch.settle(i), None);
        }
        // While a batch is live, it holds no more than a chunk unsettled.
        assert!(drive.work.used() >= used && drive.work.used() < used + 256);
        drop(batch);
        assert_eq!((drive.work.used(), request.work.used()), (used, used));
    }
    assert_eq!(drive.batch().settle(0), Some(super::SearchStopped::Exhausted));
    assert_eq!(request.work.used(), 600);
    // A live batch holds what it took; dropped, it's there for the next.
    let leg = request.shared(10);
    let mut batch = leg.batch();
    assert_eq!(batch.settle(0), None);
    assert_eq!(leg.work.used(), 10, "the batch holds the rest");
    assert_eq!(leg.settle(0), Some(super::SearchStopped::Exhausted));
    drop(batch);
    assert_eq!(leg.work.used(), 1);
    assert_eq!(leg.settle(0), None);
    assert_eq!((leg.work.used(), request.work.used()), (2, 602));
}

#[test]
fn a_work_batch_sees_cancellation_mid_chunk() {
    let request = super::SearchControl::request();
    let leg = request.for_leg();
    let mut batch = leg.batch();
    assert_eq!(batch.settle(0), None);
    assert_eq!(batch.settle(1), None);
    request.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(batch.settle(2), Some(super::SearchStopped::Cancelled));
    drop(batch);
    assert_eq!((leg.work.used(), request.work.used()), (2, 2));
}

#[test]
fn annotation_correspondence_keeps_request_control() {
    let line = [[-90.259, 38.6076], [-90.254, 38.6076]];
    let control = super::SearchControl::request();
    assert_eq!(crate::sketch::ordered_controlled(&line, &line, 50.0, &control), Ok(true));
    control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        crate::sketch::ordered_controlled(&line, &line, 50.0, &control),
        Err(super::SearchStopped::Cancelled)
    );
    let control = super::SearchControl {
        work: std::sync::Arc::new(super::WorkBudget::new(0)),
        ..super::SearchControl::default()
    };
    assert_eq!(
        crate::sketch::ordered_controlled(&line, &line, 50.0, &control),
        Err(super::SearchStopped::Exhausted)
    );
}

fn seed_network() -> Graph {
    let mut net = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [1000, 1000], [2000, 1000], [2000, -1000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (1, 4), (4, 5), (5, 2), (2, 6)] {
        net.edge(a, b).way.level = crate::kinds::BUSY;
    }
    let mut g = net.build();
    let ex = crate::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in ex.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
    g
}

#[test]
fn many_seeds_choose_the_cheapest_state_and_carry_labels() {
    let g = seed_network();
    for model in ["safer", "walk-chill"] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        assert!(m.sided() || g.has_via_bans());
        for edge in [0, 3, 6] {
            for cost in [0.0, 3.0, 80.0] {
                let seeds = [
                    Seed {
                        snap: at(&g, 0, 0.2),
                        cost,
                        seconds: cost / 2.0,
                        label: 71,
                    },
                    Seed {
                        snap: at(&g, edge, 0.8),
                        cost: 4.0,
                        seconds: 2.0,
                        label: 92,
                    },
                ];
                for backward in [false, true] {
                    let run = |tree: &mut SeedTree, seeds: &[Seed]| {
                        if backward {
                            tree.backward_seeds(&g, &m, seeds, 10_000.0, usize::MAX);
                        } else {
                            tree.forward_seeds(&g, &m, seeds, 10_000.0, usize::MAX, None);
                        }
                    };
                    let mut singles = [SeedTree::new(&g), SeedTree::new(&g)];
                    for i in 0..2 {
                        run(&mut singles[i], &seeds[i..i + 1]);
                        let mut reference = Tree::new(&g);
                        if backward {
                            reference.backward_within(&g, &m, &seeds[i].snap, 10_000.0 - seeds[i].seconds, usize::MAX);
                        } else {
                            reference.forward_within(&g, &m, &seeds[i].snap, 10_000.0 - seeds[i].seconds, usize::MAX);
                        }
                        for (state, (c, l, t)) in reference.reached() {
                            let found = singles[i].state.get(state);
                            assert!((found.0 - (c + seeds[i].cost)).abs() < 1e-4);
                            assert_eq!(found.1, l);
                            assert!((found.2 - (t + seeds[i].seconds)).abs() < 1e-4);
                        }
                    }
                    let mut many = SeedTree::new(&g);
                    run(&mut many, &seeds);
                    for (state, value) in many.reached() {
                        let a = singles[0].state.get(state);
                        let b = singles[1].state.get(state);
                        let expected = if a.0 <= b.0 { (a, 71) } else { (b, 92) };
                        assert!((value.0 - expected.0.0).abs() < 1e-4, "{model} {backward} {state}");
                        if (a.0 - b.0).abs() > 1e-4 {
                            assert_eq!(many.label(state), Some(expected.1));
                            assert!((value.2 - expected.0.2).abs() < 1e-4);
                        }
                    }
                    for state in singles.iter().flat_map(|t| t.reached().map(|v| v.0)) {
                        assert!(many.get(state).is_finite());
                    }
                    for e in 0..g.n_edges() as u32 {
                        for frac in [0.1, 0.5, 0.9] {
                            let point = at(&g, e, frac);
                            let read = |t: &SeedTree| {
                                if backward {
                                    t.from_point_labelled(&g, &m, &point)
                                } else {
                                    t.to_point_labelled(&g, &m, &point)
                                }
                            };
                            let expected = singles.iter().filter_map(read).min_by(|a, b| a.0.0.total_cmp(&b.0.0));
                            let got = read(&many);
                            assert_eq!(got.is_some(), expected.is_some());
                            if let (Some(a), Some(b)) = (got, expected) {
                                assert!((a.0.0 - b.0.0).abs() < 1e-4);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn labelled_points_match_single_seed_winners() {
    let g = seed_network();
    for model in ["safer", "walk-chill", "direct"] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        for edge in [0, 3, 6] {
            for cost in [0.0, 3.0, 80.0] {
                let seeds = [
                    Seed {
                        snap: at(&g, 0, 0.2),
                        cost,
                        seconds: cost / 2.0,
                        label: 71,
                    },
                    Seed {
                        snap: at(&g, edge, 0.8),
                        cost: 4.0,
                        seconds: 2.0,
                        label: 92,
                    },
                ];
                for backward in [false, true] {
                    let run = |seeds: &[Seed]| {
                        let mut tree = SeedTree::new(&g);
                        if backward {
                            tree.backward_seeds(&g, &m, seeds, 10_000.0, usize::MAX);
                        } else {
                            tree.forward_seeds(&g, &m, seeds, 10_000.0, usize::MAX, None);
                        }
                        tree
                    };
                    let singles = [run(&seeds[..1]), run(&seeds[1..])];
                    let many = run(&seeds);
                    for e in 0..g.n_edges() as u32 {
                        for frac in [0.0, 0.1, 0.2, 0.5, 0.8, 0.9, 1.0] {
                            let point = at(&g, e, frac);
                            let read = |tree: &SeedTree| {
                                if backward {
                                    tree.from_point_labelled(&g, &m, &point)
                                } else {
                                    tree.to_point_labelled(&g, &m, &point)
                                }
                            };
                            let expected = singles.iter().filter_map(read).min_by(|a, b| a.0.0.total_cmp(&b.0.0));
                            let got = read(&many);
                            assert_eq!(got.is_some(), expected.is_some());
                            if let (Some(got), Some(expected)) = (got, expected) {
                                assert!((got.0.0 - expected.0.0).abs() < 1e-4);
                                assert_eq!(
                                    got.1, expected.1,
                                    "{model} backward={backward} seed_edge={edge} cost={cost} edge={e} frac={frac}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn labelled_seed_ties_and_initial_states_past_the_bound() {
    let g = seed_network();
    for model in ["safer", "walk-chill", "direct"] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        let mut seeds = [
            Seed {
                snap: at(&g, 0, 0.2),
                cost: 10.0,
                seconds: 100.0,
                label: 92,
            },
            Seed {
                snap: at(&g, 0, 0.2),
                cost: 10.0,
                seconds: 100.0,
                label: 71,
            },
        ];
        for _ in 0..2 {
            for backward in [false, true] {
                let mut tree = SeedTree::new(&g);
                if backward {
                    tree.backward_seeds(&g, &m, &seeds, 1.0, usize::MAX);
                } else {
                    tree.forward_seeds(&g, &m, &seeds, 1.0, usize::MAX, None);
                }
                assert!(tree.reached().count() > 0);
                for (state, (_, _, seconds)) in tree.reached() {
                    assert!(seconds > 1.0);
                    assert_eq!(tree.label(state), Some(seeds[0].label));
                }
                let point = if backward {
                    tree.from_point_labelled(&g, &m, &seeds[0].snap)
                } else {
                    tree.to_point_labelled(&g, &m, &seeds[0].snap)
                }
                .unwrap();
                assert_eq!(point, ((10.0, 0.0, 100.0), seeds[0].label));
            }
            seeds.reverse();
        }
    }
}

#[test]
fn costly_seed_cannot_reach_behind_it_on_a_one_way() {
    let mut net = Network::new(&[[0, 0], [10000, 0]]);
    let way = &mut net.edge(0, 1).way;
    way.flags &= !crate::graph::W_BIKE_BWD;
    way.foot = 0;
    let g = net.build();
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let mut tree = SeedTree::new(&g);
    let seeds = [Seed {
        snap: at(&g, 0, 0.8),
        cost: 1000.0,
        seconds: 100.0,
        label: 7,
    }];
    tree.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
    assert!(tree.to_point_labelled(&g, &m, &at(&g, 0, 0.2)).is_none());
    assert_eq!(tree.to_point_labelled(&g, &m, &seeds[0].snap).unwrap(), ((1000.0, 0.0, 100.0), 7));
    tree.backward_seeds(&g, &m, &seeds, 10000.0, usize::MAX);
    assert!(tree.from_point_labelled(&g, &m, &at(&g, 0, 0.9)).is_none());
    tree.forward_seeds(&g, &m, &[], 10000.0, usize::MAX, None);
    assert_eq!(tree.reached().count(), 0);
    assert!(tree.to_point_labelled(&g, &m, &seeds[0].snap).is_none());
}

#[test]
fn labelled_early_stop_is_final_and_resumes() {
    let g = seed_network();
    for model in ["safer", "walk-chill"] {
        let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
        let seeds = [
            Seed {
                snap: at(&g, 0, 0.2),
                cost: 30.0,
                seconds: 10.0,
                label: 3,
            },
            Seed {
                snap: at(&g, 4, 0.7),
                cost: 10.0,
                seconds: 5.0,
                label: 8,
            },
        ];
        let all_targets = [at(&g, 0, 0.1), at(&g, 0, 0.9), at(&g, 2, 0.6)];
        for targets in [&all_targets[..1], &all_targets[..]] {
            let mut full = SeedTree::new(&g);
            full.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
            let mut early = SeedTree::new(&g);
            early.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, Some(targets));
            assert!(early.settled <= full.settled);
            assert!(!early.finished());
            for s in targets {
                assert_eq!(early.to_point_labelled(&g, &m, s), full.to_point_labelled(&g, &m, s));
            }
            early.resume(&g, &m);
            let reached = |tree: &SeedTree| {
                let mut states: Vec<_> = tree.reached().map(|(state, value)| (state, value, tree.label(state))).collect();
                states.sort_by_key(|v| v.0);
                states
            };
            assert_eq!(reached(&early), reached(&full), "{model}, {} targets", targets.len());
            eprintln!(
                "{model}, {} targets: resumed {} / full {} states",
                targets.len(),
                early.reached().count(),
                full.reached().count()
            );
            assert_eq!(early.finished(), full.finished());
            for s in targets {
                assert_eq!(early.to_point_labelled(&g, &m, s), full.to_point_labelled(&g, &m, s));
            }
        }
        let mut early = SeedTree::new(&g);
        early.control.max_settled = 0;
        early.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
        assert_eq!(early.result(), Err(SearchStopped::Exhausted));
    }
}

#[test]
fn exhausted_labelled_tree_only_exposes_proven_final_points() {
    let g = seed_network();
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let seeds = [Seed {
        snap: at(&g, 0, 0.2),
        cost: 0.0,
        seconds: 0.0,
        label: 3,
    }];
    let mut full = SeedTree::new(&g);
    full.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
    let mut proven = 0;
    for limit in 0..full.settled {
        let mut partial = SeedTree::new(&g);
        partial.control.max_settled = limit;
        partial.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
        assert_eq!(partial.result(), Err(SearchStopped::Exhausted));
        for edge in 0..g.n_edges() as u32 {
            let point = at(&g, edge, 0.5);
            if partial.point_is_final(&g, &m, &point) {
                proven += 1;
                assert_eq!(partial.to_point_labelled(&g, &m, &point), full.to_point_labelled(&g, &m, &point));
            }
        }
    }
    assert!(proven > 0);
}

#[test]
fn labelled_reach_pauses_before_a_targets_expensive_far_end() {
    let mut nodes = vec![[0, 0], [1_000_000, 0]];
    nodes.extend((1..100).map(|i| [0, i * 1000]));
    let mut net = Network::new(&nodes);
    net.edge(0, 1);
    net.edge(0, 2);
    for i in 2..100 {
        net.edge(i, i + 1);
    }
    let g = net.build();
    let m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
    let seeds = [
        Seed {
            snap: at(&g, 1, 0.1),
            cost: 10.0,
            seconds: 5.0,
            label: 1,
        },
        Seed {
            snap: at(&g, 0, 0.9),
            cost: 5000.0,
            seconds: 100.0,
            label: 2,
        },
    ];
    let targets = [at(&g, 0, 0.001)];
    let mut full = SeedTree::new(&g);
    let mut early = SeedTree::new(&g);
    full.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, None);
    early.forward_seeds(&g, &m, &seeds, 10000.0, usize::MAX, Some(&targets));
    assert!(early.paused.is_some());
    assert!(early.settled < full.settled);
    assert_eq!(early.to_point_labelled(&g, &m, &targets[0]), full.to_point_labelled(&g, &m, &targets[0]));
    early.resume(&g, &m);
    assert_eq!(early.to_point_labelled(&g, &m, &targets[0]), full.to_point_labelled(&g, &m, &targets[0]));
}

#[test]
fn tree_state_split_cost_meta_reset_and_parallel_timed_streets() {
    // Build a 12x12 street grid (enough edges to trigger multi-chunk work and
    // test both TreeState split pages and timed_streets_into_parallel parity).
    let side = 12u32;
    let mut nodes = Vec::with_capacity((side * side) as usize);
    for y in 0..side {
        for x in 0..side {
            nodes.push([-902_000_000 + (x as i32) * 1000, 386_000_000 + (y as i32) * 1000]);
        }
    }
    let mut net = Network::new(&nodes);
    for y in 0..side {
        for x in 0..side {
            let u = y * side + x;
            if x + 1 < side {
                let e = net.edge(u, u + 1);
                if y == 5 {
                    e.way.level = crate::kinds::BUSY;
                }
            }
            if y + 1 < side {
                net.edge(u, u + side);
            }
        }
    }
    let g = net.build();

    // Verify TreeState split cost/meta pages across set, get, reset, and trim.
    let mut st = TreeState::new(g.n_edges() * 2);
    st.reset();
    assert_eq!(st.cost(0), INF);
    assert_eq!(st.get(0), (INF, 0.0, 0.0));
    st.set(5, (12.5, 100.0, 22.0));
    assert_eq!(st.cost(5), 12.5);
    assert_eq!(st.meta_of(5), (100.0, 22.0));
    assert_eq!(st.get(5), (12.5, 100.0, 22.0));
    st.reset();
    assert_eq!(st.cost(5), INF);
    assert_eq!(st.get(5), (INF, 0.0, 0.0));
    st.set(5, (3.0, 40.0, 8.0));
    assert_eq!(st.get(5), (3.0, 40.0, 8.0));

    // Verify timed_streets_into_parallel (4 threads) matches sequential timed_streets bit-for-bit.
    let m = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    let d_metric = Metric::lazy(&g, crate::plan::direct_params(&m).unwrap());
    let src = at(&g, 0, 0.5);
    let seconds = 180.0;
    let how = Sampling {
        seconds,
        step: 12.5,
        top_speed: 6.0,
        margin: 100.0,
    };

    let mut fwd = Tree::new(&g);
    fwd.forward_time_capped(&g, &m, &src, seconds, 1.5, 10_000);

    let mut aux_seq = Tree::new(&g);
    let mut pts_seq = Vec::new();
    let mut runs_seq = Vec::new();
    let mut beside_seq = Vec::new();
    let cap_seq = CapCheck {
        direct: &d_metric,
        tree: &mut aux_seq,
        factor: 1.5,
        budget: 10_000,
    };
    let s_seq = fwd
        .timed_streets(
            &g,
            &m,
            &src,
            how,
            Some(cap_seq),
            |_, timed| {
                runs_seq.push(pts_seq.len()..pts_seq.len() + timed.len());
                pts_seq.extend(timed.iter().map(|t| (t.point, t.time)));
            },
            |late| beside_seq.extend_from_slice(late),
        )
        .unwrap();

    let (_, earliest) = fwd.unsettled_bound(&g, &m, &src, seconds, None).unwrap();
    let fastest = Fastest::new(&g, &m, &src, seconds, &fwd.control);
    let mut aux_par = Tree::new(&g);
    aux_par.forward_time_capped(&g, &d_metric, &src, seconds, 1.5, 10_000);
    let mut pts_par = Vec::new();
    let mut runs_par = Vec::new();
    let mut beside_par = Vec::new();
    let cap_par = CapCheck {
        direct: &d_metric,
        tree: &mut aux_par,
        factor: 1.5,
        budget: 10_000,
    };
    let hints = TimedHints {
        earliest: Some(earliest),
        fastest: Some(fastest),
        direct_searched: true,
    };
    let s_par = fwd
        .timed_streets_into_parallel(&g, &m, &src, how, Some(cap_par), hints, 4, &mut pts_par, &mut runs_par, &mut beside_par)
        .unwrap();

    assert_eq!(runs_seq, runs_par);
    assert_eq!(pts_seq.len(), pts_par.len());
    for (a, b) in pts_seq.iter().zip(&pts_par) {
        assert_eq!(a.0[0].to_bits(), b.0[0].to_bits());
        assert_eq!(a.0[1].to_bits(), b.0[1].to_bits());
        assert_eq!(a.1.to_bits(), b.1.to_bits());
    }
    assert_eq!(beside_seq, beside_par);
    assert_eq!(s_seq.bounded, s_par.bounded);
    assert_eq!(s_seq.fastest, s_par.fastest);
    assert_eq!(s_seq.unsettled, s_par.unsettled);
    assert_eq!(s_seq.work, s_par.work);
    assert_eq!(s_seq.settled, s_par.settled);
}

fn assert_tree_state_exact(resumed: &Tree, fresh: &Tree, g: &Graph, m: &Metric, forward: bool, label: &str) {
    let mut a: Vec<(u32, (u32, u32, u32))> = resumed.reached().map(|(id, (c, l, t))| (id, (c.to_bits(), l.to_bits(), t.to_bits()))).collect();
    let mut b: Vec<(u32, (u32, u32, u32))> = fresh.reached().map(|(id, (c, l, t))| (id, (c.to_bits(), l.to_bits(), t.to_bits()))).collect();
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b, "{label}: reached states mismatch ({} vs {})", a.len(), b.len());
    for e in 0..g.n_edges() as u32 {
        for frac in [0.05, 0.5, 0.95] {
            let snap = at(g, e, frac);
            let ra = if forward {
                resumed.to_point(g, m, &snap)
            } else {
                resumed.from_point(g, m, &snap)
            };
            let rb = if forward {
                fresh.to_point(g, m, &snap)
            } else {
                fresh.from_point(g, m, &snap)
            };
            assert_eq!(
                ra.map(|(c, l, t)| (c.to_bits(), l.to_bits(), t.to_bits())),
                rb.map(|(c, l, t)| (c.to_bits(), l.to_bits(), t.to_bits())),
                "{label}: point mismatch on edge {e} frac {frac}"
            );
        }
    }
}

#[test]
fn within_resume_matches_fresh_bit_for_bit_across_profiles_sides_via_oneways_and_avoid() {
    // Grid with busy arterial, quiet residential, park edges, one-way street, and via-ban.
    let side = 10u32;
    let mut nodes = Vec::with_capacity((side * side) as usize);
    for y in 0..side {
        for x in 0..side {
            nodes.push([-902_000_000 + (x as i32) * 1400, 386_000_000 + (y as i32) * 1400]);
        }
    }
    let mut net = Network::new(&nodes);
    for y in 0..side {
        for x in 0..side {
            let u = y * side + x;
            if x + 1 < side {
                let e = net.edge(u, u + 1);
                if y == 4 {
                    e.way.level = crate::kinds::BUSY;
                } else if y == 2 {
                    e.way.flags &= !crate::graph::W_BIKE_BWD;
                    e.way.foot &= !crate::graph::FOOT_BWD;
                } else if y == 6 {
                    e.area = crate::graph::AREA_PARK;
                }
            }
            if y + 1 < side {
                let e = net.edge(u, u + side);
                if x == 5 {
                    e.way.level = crate::kinds::MODERATE;
                }
            }
        }
    }
    let mut g = net.build();
    // Install a via-way ban on the grid to exercise VIA = true.
    let ban_chain = vec![0u32, 2, 4];
    let ex = crate::via_bans::expand(&[ban_chain], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in ex.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();

    let mut chill_sided = Params::builtin("walk-chill", None).unwrap();
    chill_sided.sides = true;
    let mut chill_unsided = Params::builtin("walk-chill", None).unwrap();
    chill_unsided.sides = false;
    let mut direct_unsided = Params::builtin("walk-direct", None).unwrap();
    direct_unsided.sides = false;
    let mut explore_sided = Params::builtin("walk-explore", None).unwrap();
    explore_sided.sides = true;
    let bike_safer = Params::builtin("safer", None).unwrap();

    // Avoid overlay adding heavy penalties to interior edges.
    let overlay = Arc::new(crate::cost::Overlay::new(vec![(10, 5000.0), (25, 250.0), (42, 10_000.0)]));
    let avoid_direct = Metric::lazy(&g, direct_unsided.clone()).with_overlay(overlay.clone());
    let avoid_chill_sided = Metric::lazy(&g, chill_sided.clone()).with_overlay(overlay);

    let cases: Vec<(&str, Metric)> = vec![
        ("walk-direct", Metric::cached(&g, direct_unsided)),
        ("walk-chill-unsided", Metric::cached(&g, chill_unsided)),
        ("walk-chill-sided", Metric::cached(&g, chill_sided)),
        ("walk-explore-sided", Metric::cached(&g, explore_sided)),
        ("bike-safer-via", Metric::cached(&g, bike_safer)),
        ("avoid-direct", avoid_direct),
        ("avoid-chill-sided", avoid_chill_sided),
    ];

    let limits = [200.0f32, 500.0, 1100.0];
    let max_limit = *limits.last().unwrap();
    let src = at(&g, 12, 0.37);

    for (name, m) in &cases {
        for forward in [true, false] {
            let mut resumed = Tree::new(&g);
            let ctl_res = SearchControl::request();
            resumed.control = ctl_res.clone();

            let mut total_resumed = 0usize;
            let mut total_fresh = 0usize;

            for (idx, &sec) in limits.iter().enumerate() {
                if idx == 0 {
                    if forward {
                        resumed.forward_within_resumable(&g, m, &src, sec, max_limit, usize::MAX);
                    } else {
                        resumed.backward_within_resumable(&g, m, &src, sec, max_limit, usize::MAX);
                    }
                } else {
                    resumed.widen_within(&g, m, sec, usize::MAX);
                }
                assert!(resumed.result().is_ok());
                total_resumed += resumed.settled;

                let mut fresh = Tree::new(&g);
                if forward {
                    fresh.forward_within(&g, m, &src, sec, usize::MAX);
                } else {
                    fresh.backward_within(&g, m, &src, sec, usize::MAX);
                }
                total_fresh += fresh.settled;

                let tag = format!("{name} fwd={forward} sec={sec}");
                assert_tree_state_exact(&resumed, &fresh, &g, m, forward, &tag);
            }
            assert_eq!(ctl_res.work.used(), total_resumed, "{name} fwd={forward}: work budget matches settled");
            assert!(
                total_resumed < total_fresh,
                "{name} fwd={forward}: resumed ({total_resumed}) must be strictly less than fresh ({total_fresh})"
            );
            resumed.trim();
            assert!(resumed.within_resume.is_none());
        }
    }
}

#[test]
fn within_resume_phase2_rollback_prevents_ghost_states_and_handles_multilevel_jump() {
    // Adversarial diamond graph:
    //   0 -> 1 -> 2 -> 3: short busy arterial (fast time, very high walk-chill cost)
    //   0 -> 4 -> 5 -> 6 -> 1: longer park detour (slower time > s1*1.1 and > s2*1.1,
    //     lower walk-chill cost than 0 -> 1!)
    // At s1: park detour is pruned before reaching node 1; busy arterial reaches 1, 2, 3 in Phase 2.
    // At s2: park detour reaches node 1 cheaper than the busy arterial, WITH time > s2*1.1,
    //   so in a fresh s2 search node 1's outgoing edge 1->2 is pruned and 2->3 is NEVER reached.
    // Phase-2 rollback MUST clear ghost states 2 and 3 so resumed s1->s2 matches fresh s2 bit-for-bit,
    // and then s2->s3 expands through 1 to reach 2 and 3 identically to fresh s3!
    let mut net = Network::new(&[
        [0, 0],           // 0
        [3_000, 0],       // 1 (~330 m busy road: ~240 s, walk-chill cost ~1300)
        [5_000, 0],       // 2
        [7_000, 0],       // 3
        [0, 3_000],       // 4
        [3_000, 6_000],   // 5
        [6_000, 3_000],   // 6 (park detour ~1100 m: ~790 s, walk-chill cost ~770 < 1300!)
        [0, -12_000],     // 7 (single very long edge jumping from s1 past s2*1.1 into s3)
        [2_000, -12_000], // 8
    ]);
    net.edge(0, 1).way.level = crate::kinds::BUSY;
    net.edge(1, 2);
    net.edge(2, 3);
    for (a, b) in [(0, 4), (4, 5), (5, 6), (6, 1)] {
        let e = net.edge(a, b);
        e.area = crate::graph::AREA_PARK;
    }
    net.edge(0, 7).area = crate::graph::AREA_PARK;
    net.edge(7, 8);
    let g = net.build();

    let mut chill = Params::builtin("walk-chill", None).unwrap();
    chill.sides = false;
    let m = Metric::cached(&g, chill);
    let src = at(&g, 0, 0.05);

    // Choose s1, s2, s3 so park detour beats busy arterial on cost while exceeding s2 * 1.1!
    let limits = [450.0f32, 680.0, 2000.0];
    let max_limit = *limits.last().unwrap();

    for forward in [true, false] {
        let mut resumed = Tree::new(&g);
        for (idx, &sec) in limits.iter().enumerate() {
            if idx == 0 {
                if forward {
                    resumed.forward_within_resumable(&g, &m, &src, sec, max_limit, usize::MAX);
                } else {
                    resumed.backward_within_resumable(&g, &m, &src, sec, max_limit, usize::MAX);
                }
            } else {
                resumed.widen_within(&g, &m, sec, usize::MAX);
            }
            let mut fresh = Tree::new(&g);
            if forward {
                fresh.forward_within(&g, &m, &src, sec, usize::MAX);
            } else {
                fresh.backward_within(&g, &m, &src, sec, usize::MAX);
            }
            assert_tree_state_exact(&resumed, &fresh, &g, &m, forward, &format!("adversarial fwd={forward} sec={sec}"));
        }
    }
}

#[test]
fn within_resume_respects_budget_exhaustion_and_cancellation() {
    let g = seed_network();
    let m = Metric::cached(&g, Params::builtin("walk-chill", None).unwrap());
    let src = at(&g, 0, 0.25);

    for forward in [true, false] {
        // 1. Small logical budget cap: resumed must match fresh at exact same budget.
        for budget in [1usize, 3, 6] {
            let mut resumed = Tree::new(&g);
            if forward {
                resumed.forward_within_resumable(&g, &m, &src, 5.0, 500.0, budget);
            } else {
                resumed.backward_within_resumable(&g, &m, &src, 5.0, 500.0, budget);
            }
            resumed.widen_within(&g, &m, 500.0, budget);
            assert!(resumed.result().is_ok());

            let mut fresh = Tree::new(&g);
            if forward {
                fresh.forward_within(&g, &m, &src, 500.0, budget);
            } else {
                fresh.backward_within(&g, &m, &src, 500.0, budget);
            }
            assert_tree_state_exact(&resumed, &fresh, &g, &m, forward, &format!("budget={budget} fwd={forward}"));
        }

        // 2. Cancellation before widen_within must immediately report Cancelled.
        let ctl = SearchControl::request();
        let mut t = Tree::new(&g);
        t.control = ctl.clone();
        if forward {
            t.forward_within_resumable(&g, &m, &src, 5.0, 500.0, usize::MAX);
        } else {
            t.backward_within_resumable(&g, &m, &src, 5.0, 500.0, usize::MAX);
        }
        assert!(t.result().is_ok());
        ctl.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        t.widen_within(&g, &m, 500.0, usize::MAX);
        assert_eq!(t.result(), Err(SearchStopped::Cancelled));
        assert_eq!(t.settled, 0);

        // 3. Work budget exhaustion during widen_within must report Exhausted.
        let mut probe = Tree::new(&g);
        if forward {
            probe.forward_within(&g, &m, &src, 5.0, usize::MAX);
        } else {
            probe.backward_within(&g, &m, &src, 5.0, usize::MAX);
        }
        let s1_work = probe.settled;
        let tight = SearchControl {
            work: std::sync::Arc::new(WorkBudget::new(s1_work + 1)),
            ..SearchControl::default()
        };
        let mut t = Tree::new(&g);
        t.control = tight.clone();
        if forward {
            t.forward_within_resumable(&g, &m, &src, 5.0, 500.0, usize::MAX);
        } else {
            t.backward_within_resumable(&g, &m, &src, 5.0, 500.0, usize::MAX);
        }
        assert!(t.result().is_ok());
        t.widen_within(&g, &m, 500.0, usize::MAX);
        assert_eq!(t.result(), Err(SearchStopped::Exhausted));
        assert_eq!(tight.work.used(), s1_work + 1);
    }
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "with_abort overwrites an existing abort signal")]
fn with_abort_rejects_nesting_in_debug() {
    let base = SearchControl::request();
    let first = base.with_abort(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let _nested = first.with_abort(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
}
