use sidewinder_core::car::{CAR_ENDS_FWD, CAR_ENDS_ONLY, CarWay};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_FOOT};
use sidewinder_core::hierarchy::customize::{Encoding, Potentials, direction_weights, exact, pruned_with};
use sidewinder_core::hierarchy::rphast::{NodeRphastQuery, NodeTargetSelection};
use sidewinder_core::hierarchy::turn_table::{self, MatrixCell, Outcome, SharedForwardQuery, TurnTable, TurnTableRphastQuery, TurnTableTargetSelection};
use sidewinder_core::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order};
use sidewinder_core::kinds::{BUSY, MODERATE, N_BLOCKS_BIKE, N_BLOCKS_CAR, N_CAR_BAN, N_SIGNALS, N_TURN_BAN, N_VIA_BAN, RoadClass};
use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay, View};
use sidewinder_core::route;
use sidewinder_core::search::potential;
use sidewinder_core::search::{Search, SearchControl, SearchStopped, Snap, Tree, WorkBudget};
use sidewinder_core::test_support::{Network, at, close};
use sidewinder_core::via_bans;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::{Arc, OnceLock};

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn next(&mut self, n: u32) -> u32 {
        (self.next_u64() % u64::from(n)) as u32
    }
    fn frac(&mut self) -> f64 {
        (self.next(999) as f64 + 0.5) / 1000.0
    }
}

fn keep<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

/// Directed-edge Dijkstra over junctions (turns excluded) for verifying Node RPHAST.
fn node_dijkstra(g: &Graph, weights: &[f32], src: u32) -> Vec<f64> {
    #[derive(Clone, Copy)]
    struct Item(f64, u32);
    impl PartialEq for Item {
        fn eq(&self, o: &Self) -> bool {
            self.0.to_bits() == o.0.to_bits()
        }
    }
    impl Eq for Item {}
    impl PartialOrd for Item {
        fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
            Some(self.cmp(o))
        }
    }
    impl Ord for Item {
        fn cmp(&self, o: &Self) -> Ordering {
            o.0.total_cmp(&self.0)
        }
    }
    let n = g.n_nodes();
    let mut dist = vec![f64::INFINITY; n];
    let mut heap = BinaryHeap::new();
    dist[src as usize] = 0.0;
    heap.push(Item(0.0, src));
    while let Some(Item(d, u)) = heap.pop() {
        if d > dist[u as usize] {
            continue;
        }
        for &de in g.out_arcs(u) {
            let w = weights[de as usize];
            if !w.is_finite() {
                continue;
            }
            let v = g.head(de);
            let nd = d + f64::from(w);
            if nd < dist[v as usize] {
                dist[v as usize] = nd;
                heap.push(Item(nd, v));
            }
        }
    }
    dist
}

/// Rich adversarial graph: jittered grid + diagonals + busy roads + signals +
/// one-ways + parallel edges + self-loop + barriers + explicit 1-junction turn
/// bans + disconnected island + car ways.
fn adversarial_graph(seed: u64, side: u32) -> Graph {
    let mut rng = Rng(seed);
    let mut nodes: Vec<[i32; 2]> = (0..side * side)
        .map(|i| {
            let (x, y) = ((i % side) as i32, (i / side) as i32);
            [-900_000_000 + x * 2500 + rng.next(700) as i32, 380_000_000 + y * 2200 + rng.next(700) as i32]
        })
        .collect();
    let island = nodes.len() as u32;
    nodes.extend([[-890_000_000, 390_000_000], [-890_000_000, 390_003_000], [-889_997_000, 390_000_000]]);

    let mut net = Network::new(&nodes);
    for (i, flag) in net.flags.iter_mut().enumerate() {
        if i < (side * side) as usize {
            if rng.next(7) == 0 {
                *flag |= N_SIGNALS;
            }
            if rng.next(29) == 0 {
                *flag |= N_BLOCKS_BIKE;
            }
            if rng.next(31) == 0 {
                *flag |= N_BLOCKS_CAR;
            }
        }
    }

    let mut car_ways: Vec<CarWay> = Vec::new();
    let mut add_edge = |a: u32, b: u32, rng: &mut Rng, force_parallel: bool| {
        let s = net.edge(a, b);
        let roll = rng.next(12);
        let (mut fwd_kmh, mut bwd_kmh) = (40u8, 40u8);
        if roll == 0 || roll == 1 {
            s.way.road_class = RoadClass::Primary as u8;
            s.way.level = BUSY;
            s.way.maxspeed_fwd = 60.0;
            s.way.maxspeed_bwd = 60.0;
            fwd_kmh = 60;
            bwd_kmh = 60;
        } else if roll == 2 {
            s.way.road_class = RoadClass::Secondary as u8;
            s.way.level = MODERATE;
            fwd_kmh = 50;
            bwd_kmh = 50;
        } else if roll == 3 {
            s.way.flags = W_BIKE | W_BIKE_FWD | W_FOOT;
            bwd_kmh = 0;
        } else if roll == 4 {
            s.way.flags = W_BIKE | W_BIKE_BWD | W_FOOT;
            fwd_kmh = 0;
        } else if roll == 5 && !force_parallel {
            s.way.road_class = RoadClass::Cycleway as u8;
            fwd_kmh = 0;
            bwd_kmh = 0;
        }
        if force_parallel {
            let mid = [
                (nodes[a as usize][0] + nodes[b as usize][0]) / 2 + 250,
                (nodes[a as usize][1] + nodes[b as usize][1]) / 2 + 250,
            ];
            s.shape = vec![nodes[a as usize], mid, nodes[b as usize]];
            s.way.bike_speed_fwd = 22.0;
            s.way.bike_speed_bwd = 14.0;
        }
        car_ways.push(CarWay {
            fwd: fwd_kmh,
            bwd: bwd_kmh,
            flags: 0,
            _pad: 0,
        });
    };

    for y in 0..side {
        for x in 0..side {
            let a = y * side + x;
            if x + 1 < side && rng.next(11) != 0 {
                add_edge(a, a + 1, &mut rng, false);
                if rng.next(15) == 0 {
                    add_edge(a, a + 1, &mut rng, true);
                }
            }
            if y + 1 < side && rng.next(11) != 0 {
                add_edge(a, a + side, &mut rng, false);
            }
            if x + 1 < side && y + 1 < side && rng.next(6) == 0 {
                add_edge(a, a + side + 1, &mut rng, false);
            }
        }
    }

    let loop_node = (side / 2) * side + (side / 2);
    {
        let p = nodes[loop_node as usize];
        let s = net.edge(loop_node, loop_node);
        s.shape = vec![p, [p[0] + 300, p[1]], [p[0] + 300, p[1] + 300], p];
        car_ways.push(CarWay {
            fwd: 25,
            bwd: 25,
            flags: 0,
            _pad: 0,
        });
    }

    net.edge(island, island + 1);
    car_ways.push(CarWay {
        fwd: 30,
        bwd: 30,
        flags: 0,
        _pad: 0,
    });
    net.edge(island + 1, island + 2);
    car_ways.push(CarWay {
        fwd: 30,
        bwd: 30,
        flags: 0,
        _pad: 0,
    });

    let mut g = net.build();
    let mut turn_bans: Vec<[u32; 2]> = Vec::new();
    let mut car_turn_bans: Vec<[u32; 2]> = Vec::new();
    let mut node_flags = g.node_flags.to_vec();
    for v in 0..(side * side) {
        let arcs = g.out_arcs(v);
        if arcs.len() >= 3 && rng.next(6) == 0 {
            let from_de = arcs[0] ^ 1;
            let to_de = arcs[1];
            turn_bans.push([from_de, to_de]);
            node_flags[v as usize] |= u32::from(N_TURN_BAN);
            if rng.next(2) == 0 {
                car_turn_bans.push([from_de, to_de]);
                node_flags[v as usize] |= u32::from(N_CAR_BAN);
            }
        }
    }
    turn_bans.sort_unstable();
    turn_bans.dedup();
    car_turn_bans.sort_unstable();
    car_turn_bans.dedup();

    g.node_flags = keep(node_flags);
    g.turn_bans = keep(turn_bans);
    g.car_turn_bans = keep(car_turn_bans);
    g.car_ways = keep(car_ways);
    g.car_roads = true;
    g
}

fn build_turn_table(
    g: &Graph,
    h: Arc<sidewinder_core::hierarchy::Hierarchy>,
    down: Arc<sidewinder_core::hierarchy::Down>,
    name: &str,
    p: &Params,
    perfect: bool,
) -> Arc<TurnTable> {
    let profile = turn_table::Profile::of(g, name, p).unwrap();
    let c = turn_table::customize_with(g, &h, &down, &profile, perfect, &|| false).unwrap();
    Arc::new(TurnTable::from_customized(h, down, Arc::new(OnceLock::new()), c))
}

/// Randomized differential verification of Node-level RPHAST (`SWWGHT04`)
/// against `potential::Query` and exact directed Dijkstra across both `F32`
/// and `U16` encodings and both basic and perfectly pruned customizations.
#[test]
fn node_rphast_matches_potential_query_and_dijkstra() {
    for seed in [101u64, 202] {
        let g = adversarial_graph(seed, 10);
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = h.down();
        let n = g.n_nodes() as u32;
        let mut rng = Rng(seed * 97 + 13);

        for model in ["safer", "direct", "walk-direct"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            let w = direction_weights(&m, !m.sided());

            for pruned in [false, true] {
                let exact_w = if pruned {
                    pruned_with(&h, &down, &j, &w, 0).0
                } else {
                    exact(&h, &down, &j, &w)
                };
                for encoding in [Encoding::F32, Encoding::U16] {
                    let pot = Potentials::of_exact(h.clone(), &exact_w, encoding);

                    // Pick targets including duplicates and island nodes.
                    let mut targets: Vec<u32> = (0..18).map(|_| rng.next(n)).collect();
                    targets.push(targets[0]);
                    targets.push(n - 1);
                    let sel = NodeTargetSelection::new(&pot, &targets);
                    assert_eq!(sel.n_targets(), targets.len());

                    // Test M = 1, 4, 9 (covering remainder, exact SIMD batch, and multi-batch).
                    let srcs: Vec<u32> = (0..9).map(|_| rng.next(n)).collect();
                    let mut rphast = NodeRphastQuery::default();
                    let table = rphast.many_to_many(&pot, &sel, &srcs);
                    assert_eq!(table.len(), srcs.len() * targets.len());

                    let mut pot_q = potential::Query::default();
                    let mut row_single = vec![0.0f32; targets.len()];

                    for (si, &s) in srcs.iter().enumerate() {
                        rphast.one_to_many(&pot, &sel, s, &mut row_single);
                        let dijk = node_dijkstra(&g, &w, s);

                        for (ti, &t) in targets.iter().enumerate() {
                            let got_m2m = table[si * targets.len() + ti];
                            let got_12m = row_single[ti];
                            assert_eq!(got_m2m.to_bits(), got_12m.to_bits(), "M×N vs 1×N mismatch");

                            pot_q.prepare(&pot, &[(t, 0.0)]);
                            let got_pot = pot_q.get(&pot, s);
                            let want_dijk = dijk[t as usize];

                            if !want_dijk.is_finite() {
                                assert!(!got_m2m.is_finite(), "false finite path {model} {encoding:?} {s}->{t}");
                                assert!(!got_pot.is_finite());
                            } else {
                                assert!(got_m2m.is_finite(), "missed path {model} {encoding:?} {s}->{t}");
                                // Strict lower-bound admissibility: never overestimates true Dijkstra.
                                assert!(
                                    f64::from(got_m2m) <= want_dijk,
                                    "overestimated {model} {encoding:?} pruned={pruned}: {got_m2m} > {want_dijk}"
                                );
                                // Matches potential::Query within tiny f32 multi-hop rounding.
                                let tol = (got_m2m.abs() * 2e-5).max(1e-4);
                                assert!(
                                    (got_m2m - got_pot).abs() <= tol,
                                    "pot mismatch {model} {encoding:?} pruned={pruned}: rphast={got_m2m} pot={got_pot}"
                                );
                                if encoding == Encoding::F32 {
                                    let f32_tol = (want_dijk * 1e-5).max(1e-4);
                                    assert!(
                                        (f64::from(got_m2m) - want_dijk).abs() <= f32_tol,
                                        "F32 exactness mismatch {model} pruned={pruned}: rphast={got_m2m} dijk={want_dijk}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Empty targets / sources and cancellation check.
    let g = adversarial_graph(303, 6);
    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
    let pot = Potentials::customize(h, &j, &direction_weights(&m, true), Encoding::U16);
    let empty_sel = NodeTargetSelection::new(&pot, &[]);
    let mut q = NodeRphastQuery::default();
    assert!(q.many_to_many(&pot, &empty_sel, &[0, 1]).is_empty());

    let sel = NodeTargetSelection::new(&pot, &[0, 1, 2]);
    let control = SearchControl::default();
    control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    let err = q.many_to_many_seeds_controlled(&pot, &sel, &[&[(0, 0.0)], &[(1, 0.0)]], &control).unwrap_err();
    assert_eq!(err, SearchStopped::Cancelled);
}

/// Differential verification of BOTH `SharedForwardQuery` (`1×N`) and
/// `TurnTableRphastQuery` (`1×N` and `M×N`) against A* (`Search::route` with
/// `disable_turn_tables = true`) and `Tree::forward_time` across bike, walk,
/// and car profiles, both basic and perfectly pruned turn tables.
#[test]
fn turn_table_rphast_and_shared_match_exact_search_and_tree() {
    let g = adversarial_graph(0x000C_0FFE_E276, 10);
    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());

    let mut rng = Rng(0x0BAD_5EED);
    let ne = g.n_edges() as u32;
    let srcs: Vec<Snap> = (0..6).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    let mut dsts: Vec<Snap> = (0..18).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    // Include same-edge forward, same-edge backward, duplicate, and island targets.
    dsts.push(at(&g, srcs[0].edge, (srcs[0].frac + 0.2).min(0.95)));
    dsts.push(at(&g, srcs[0].edge, (srcs[0].frac - 0.2).max(0.05)));
    dsts.push(dsts[0]);
    dsts.push(at(&g, ne - 1, 0.5));

    let mut astar = Search::new(&g);
    astar.disable_turn_tables = true;
    let mut shared_q = SharedForwardQuery::default();
    let mut rphast_q = TurnTableRphastQuery::default();
    let mut tree = Tree::new(&g);
    let control = SearchControl::default();

    for (name, perfect) in [("direct", true), ("safer", true), ("safer", false), ("walk-direct", true), ("car", true)] {
        let mut p = Params::builtin(name, None).unwrap();
        p.sides = false;
        let tt = build_turn_table(&g, h.clone(), down.clone(), name, &p, perfect);
        let m = Metric::lazy(&g, p).with_turn_table(Some(tt.clone()));
        assert!(turn_table::metric_eligible(&m).is_some());

        let sel = TurnTableTargetSelection::new(&tt, &g, &m, &dsts, &control).unwrap();
        let (m2m_cells, _) = rphast_q.many_to_many(&tt, &g, &m, &sel, &srcs, &control).unwrap();
        let m2m_costs = rphast_q.many_to_many_costs(&tt, &g, &m, &sel, &srcs);
        assert_eq!(m2m_cells.len(), srcs.len() * dsts.len());
        assert_eq!(m2m_costs.len(), srcs.len() * dsts.len());

        let mut shared_row = vec![MatrixCell::Unreachable; dsts.len()];
        let mut rphast_row = vec![MatrixCell::Unreachable; dsts.len()];

        for (si, src) in srcs.iter().enumerate() {
            shared_q.one_to_many(&tt, &g, &m, src, &dsts, &control, &mut shared_row).unwrap();
            rphast_q.one_to_many(&tt, &g, &m, &sel, src, &control, &mut rphast_row).unwrap();
            if !m.is_car() {
                tree.forward_time(&g, &m, src, 1e6);
            }

            for (di, dst) in dsts.iter().enumerate() {
                let c_shared = shared_row[di];
                let c_rphast_1 = rphast_row[di];
                let c_rphast_m = m2m_cells[si * dsts.len() + di];
                let c_cost_only = m2m_costs[si * dsts.len() + di];

                let expected = astar.route(&g, &m, src, dst);
                match expected {
                    None => {
                        assert_eq!(c_shared, MatrixCell::Unreachable, "{name} perfect={perfect} ({si},{di})");
                        assert_eq!(c_rphast_1, MatrixCell::Unreachable, "{name} perfect={perfect} ({si},{di})");
                        assert_eq!(c_rphast_m, MatrixCell::Unreachable, "{name} perfect={perfect} ({si},{di})");
                        assert!(!c_cost_only.is_finite());
                    }
                    Some(found) => {
                        let (want_d, want_t) = route::measure(&g, &m, &found, src, dst);
                        let tol = (found.weight.abs() * 1e-3).max(1e-2);
                        assert!(
                            (c_cost_only - found.weight).abs() <= tol,
                            "cost-only mismatch {name} ({si},{di}): got {c_cost_only} want {}",
                            found.weight
                        );

                        for (label, cell) in [("shared", c_shared), ("rphast_1xN", c_rphast_1), ("rphast_MxN", c_rphast_m)] {
                            let MatrixCell::Reached { cost, distance, duration } = cell else {
                                panic!("{label} unexpected cell {cell:?} for {name} ({si},{di})");
                            };
                            assert!(
                                (cost - found.weight).abs() <= tol,
                                "{label} cost mismatch {name} ({si},{di}): {cost} vs {}",
                                found.weight
                            );
                            // On unique-cost paths distance and duration agree exactly; on exact ties
                            // (parallel symmetric edges) cost matches identically.
                            if (distance - want_d).abs() > 0.5 || (duration - want_t).abs() > 0.5 {
                                // Only acceptable if exact tie in cost; check strict cost parity.
                                assert!(
                                    (cost - found.weight).abs() <= 1e-3,
                                    "{label} dist/dur mismatch without tie {name} ({si},{di}): ({distance},{duration}) vs ({want_d},{want_t})"
                                );
                            }
                        }

                        if !m.is_car()
                            && let Some((tc, td, tt_s)) = tree.to_point(&g, &m, dst)
                        {
                            let MatrixCell::Reached { cost, distance, duration } = c_rphast_m else {
                                unreachable!()
                            };
                            assert!((cost - tc).abs() <= tol, "vs tree cost {name}: {cost} vs {tc}");
                            if (distance - f64::from(td)).abs() > 0.5 {
                                assert!((cost - tc).abs() <= 1e-3);
                            }
                            if (duration - f64::from(tt_s)).abs() > 0.5 {
                                assert!((cost - tc).abs() <= 1e-3);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Multi-edge via-bans must trigger per-cell `ViaBanFallback` (leaving sibling
/// cells intact), and `SearchControl` exhaustion / cancellation / car ends-only
/// / `metric_eligible` rules must be enforced identically across both engines.
#[test]
fn turn_table_rphast_via_bans_eligibility_and_controls() {
    // 5-node diamond: 0 -> 1 -> 2 -> 3 (direct, banned by via-ban [0->1, 1->2, 2->3]),
    // detour 0 -> 4 -> 3, plus extra target on 0 -> 1 (unaffected by via-ban).
    let mut net = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [15_000, 12_000]]);
    net.edge(0, 1); // e0
    net.edge(1, 2); // e1
    net.edge(2, 3); // e2
    net.edge(0, 4); // e3
    net.edge(4, 3); // e4
    let mut g = net.build();

    let expanded = via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for &v in &expanded.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = keep(flags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);

    // Also add car ways with one ends-only stretch (e4).
    let mut car_ways = vec![
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        };
        g.n_edges()
    ];
    car_ways[4].flags = CAR_ENDS_ONLY;
    g.car_ways = keep(car_ways);
    g.car_ends = keep(vec![[4, 1]]);
    g.car_roads = true;

    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 2,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());

    let p = Params::builtin("direct", None).unwrap();
    let tt = build_turn_table(&g, h.clone(), down.clone(), "direct", &p, true);
    let m = Metric::lazy(&g, p.clone()).with_turn_table(Some(tt.clone()));

    let src = at(&g, 0, 0.2);
    let dst_banned = at(&g, 2, 0.8); // optimal 1-junction path violates via-ban [0, 2, 4]
    let dst_clean = at(&g, 1, 0.5); // unaffected
    let dsts = [dst_banned, dst_clean];

    let mut shared = SharedForwardQuery::default();
    let mut rphast = TurnTableRphastQuery::default();
    let control = SearchControl::default();
    let sel = TurnTableTargetSelection::new(&tt, &g, &m, &dsts, &control).unwrap();

    let mut out_shared = [MatrixCell::Unreachable; 2];
    let mut out_rphast = [MatrixCell::Unreachable; 2];
    shared.one_to_many(&tt, &g, &m, &src, &dsts, &control, &mut out_shared).unwrap();
    rphast.one_to_many(&tt, &g, &m, &sel, &src, &control, &mut out_rphast).unwrap();

    assert_eq!(out_shared[0], MatrixCell::Fallback(Outcome::ViaBanFallback));
    assert_eq!(out_rphast[0], MatrixCell::Fallback(Outcome::ViaBanFallback));
    assert!(matches!(out_shared[1], MatrixCell::Reached { .. }));
    assert!(matches!(out_rphast[1], MatrixCell::Reached { .. }));

    // Control exhaustion & cancellation.
    let exhausted_ctrl = SearchControl {
        max_settled: 1,
        ..SearchControl::default()
    };
    assert_eq!(
        shared.one_to_many(&tt, &g, &m, &src, &dsts, &exhausted_ctrl, &mut out_shared).unwrap_err(),
        SearchStopped::Exhausted
    );
    assert_eq!(
        rphast.one_to_many(&tt, &g, &m, &sel, &src, &exhausted_ctrl, &mut out_rphast).unwrap_err(),
        SearchStopped::Exhausted
    );

    let cancelled_ctrl = SearchControl::default();
    cancelled_ctrl.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        shared.one_to_many(&tt, &g, &m, &src, &dsts, &cancelled_ctrl, &mut out_shared).unwrap_err(),
        SearchStopped::Cancelled
    );
    assert_eq!(
        rphast.one_to_many(&tt, &g, &m, &sel, &src, &cancelled_ctrl, &mut out_rphast).unwrap_err(),
        SearchStopped::Cancelled
    );

    // Metric eligibility checks: overlay, sides, rider_ends private view.
    let overlay_m = Metric::lazy(&g, p.clone())
        .with_turn_table(Some(tt.clone()))
        .with_overlay(Arc::new(sidewinder_core::cost::Overlay::new(vec![(1, 100.0)])));
    assert!(turn_table::metric_eligible(&overlay_m).is_none());

    let sided_p = Params {
        foot: true,
        sides: true,
        ..p.clone()
    };
    let sided_m = Metric::lazy(&g, sided_p).with_turn_table(Some(tt.clone()));
    assert!(turn_table::metric_eligible(&sided_m).is_none());

    let mut g_priv = g.clone();
    g_priv.rider_ways = keep(vec![RiderWay {
        way: 0,
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: W_BIKE | W_BIKE_FWD | W_BIKE_BWD,
        foot: 0,
        foot_priority: 0,
        flags3: 0,
        _pad: [0; 3],
    }]);
    g_priv.bike_ends = keep(vec![[0, 1]]);
    g_priv.rider_end_bits = keep(vec![1u32]);
    let priv_m = Metric::lazy(&g_priv, p).with_turn_table(Some(tt)).with_rider_view(View::everywhere());
    assert!(turn_table::metric_eligible(&priv_m).is_none());

    // Car ends-only snap yields Ineligible fallback per cell.
    let car_p = Params::builtin("car", None).unwrap();
    let car_tt = build_turn_table(&g, h, down, "car", &car_p, true);
    let car_m = Metric::lazy(&g, car_p).with_turn_table(Some(car_tt.clone()));
    let car_dsts = [at(&g, 4, 0.5), at(&g, 1, 0.5)];
    let car_sel = TurnTableTargetSelection::new(&car_tt, &g, &car_m, &car_dsts, &control).unwrap();
    let mut car_out = [MatrixCell::Unreachable; 2];
    rphast.one_to_many(&car_tt, &g, &car_m, &car_sel, &src, &control, &mut car_out).unwrap();
    assert_eq!(car_out[0], MatrixCell::Fallback(Outcome::Ineligible));
    assert!(matches!(car_out[1], MatrixCell::Reached { .. }));
    let _ = close;
}

/// Regression: a junction with degree >= 16 populates `up_wide` /
/// `down_wide`; port-mask filtering on `d <= 16` junctions in the same graph
/// must stay active and decode `WIDE_PORT` entries without error.
#[test]
fn wide_port_hub_and_neighboring_low_degree_junctions_match_exact_search() {
    // Central hub (node 0) with 20 spokes (nodes 1..=20), outer ring connecting
    // spokes (degree 3 each), plus an attached 4x4 grid off spoke 1 so the
    // graph mixes degree-20 and degree <= 16 junctions.
    let mut nodes: Vec<[i32; 2]> = Vec::new();
    nodes.push([0, 0]);
    for i in 0..20 {
        let ang = (i as f64) * std::f64::consts::TAU / 20.0;
        nodes.push([(ang.cos() * 4000.0) as i32, (ang.sin() * 4000.0) as i32]);
    }
    let grid_base = nodes.len() as u32;
    for y in 0..4i32 {
        for x in 0..4i32 {
            nodes.push([5000 + x * 1500, -2000 + y * 1500]);
        }
    }

    let mut net = Network::new(&nodes);
    for i in 1..=20u32 {
        net.edge(0, i);
    }
    for i in 0..20u32 {
        net.edge(1 + i, 1 + ((i + 1) % 20));
    }
    net.edge(1, grid_base);
    net.edge(2, grid_base + 12);
    for y in 0..4u32 {
        for x in 0..4u32 {
            let a = grid_base + y * 4 + x;
            if x + 1 < 4 {
                net.edge(a, a + 1);
            }
            if y + 1 < 4 {
                net.edge(a, a + 4);
            }
        }
    }
    let g = net.build();
    assert_eq!(g.out_arcs(0).len(), 20);

    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());
    let p = Params::builtin("safer", None).unwrap();
    let tt = build_turn_table(&g, h, down, "safer", &p, true);
    assert!(
        !tt.up_wide.is_empty() || !tt.down_wide.is_empty(),
        "20-spoke hub must exercise WIDE_PORT escapes"
    );
    let m = Metric::lazy(&g, p).with_turn_table(Some(tt.clone()));

    let mut rng = Rng(0x571D_E016);
    let ne = g.n_edges() as u32;
    let srcs: Vec<Snap> = (0..6).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    let mut dsts: Vec<Snap> = (0..20).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    // Explicitly include spokes 15..19 and grid edges.
    for e in [15u32, 16, 17, 18, 19, ne - 1, ne - 2] {
        dsts.push(at(&g, e, 0.5));
    }

    let control = SearchControl::default();
    let sel = TurnTableTargetSelection::new(&tt, &g, &m, &dsts, &control).unwrap();
    let mut shared = SharedForwardQuery::default();
    let mut rphast = TurnTableRphastQuery::default();
    let mut astar = Search::new(&g);
    astar.disable_turn_tables = true;

    let (m2m, _) = rphast.many_to_many(&tt, &g, &m, &sel, &srcs, &control).unwrap();
    let m2m_costs = rphast.many_to_many_costs(&tt, &g, &m, &sel, &srcs);

    let mut shared_row = vec![MatrixCell::Unreachable; dsts.len()];
    let mut rphast_row = vec![MatrixCell::Unreachable; dsts.len()];
    for (si, src) in srcs.iter().enumerate() {
        shared.one_to_many(&tt, &g, &m, src, &dsts, &control, &mut shared_row).unwrap();
        rphast.one_to_many(&tt, &g, &m, &sel, src, &control, &mut rphast_row).unwrap();
        for (di, dst) in dsts.iter().enumerate() {
            let found = astar.route(&g, &m, src, dst).unwrap();
            let tol = (found.weight.abs() * 1e-4).max(1e-3);
            let cost_only = m2m_costs[si * dsts.len() + di];
            assert!(
                (cost_only - found.weight).abs() <= tol,
                "cost-only wide mismatch: {cost_only} vs {}",
                found.weight
            );
            for (label, cell) in [
                ("shared", shared_row[di]),
                ("rphast_1xN", rphast_row[di]),
                ("rphast_MxN", m2m[si * dsts.len() + di]),
            ] {
                let MatrixCell::Reached { cost, .. } = cell else {
                    panic!("{label} unexpected cell {cell:?} on wide-port graph");
                };
                assert!((cost - found.weight).abs() <= tol, "{label} wide mismatch: {cost} vs {}", found.weight);
            }
        }
    }
    turn_table::trim_pair(&mut shared, &mut rphast);
}

/// Regression tests for RPHAST cancellation, budgets, and car eligibility:
/// - `TurnTableTargetSelection::new` honours cancellation, `max_settled`, and `WorkBudget`.
/// - `NodeRphastQuery::many_to_many_seeds_controlled` enforces `max_settled` & `WorkBudget`
///   and keeps compact scratch via `ScratchRankMap`.
/// - `TurnTableRphastQuery::one_to_many_costs` returns `INF` on car ends-only stretches
///   (including same-edge snaps on `CAR_ENDS_FWD` / `CAR_ENDS_ONLY`).
/// - `SearchControl::with_abort` cancels searches without mutating parent `cancelled`.
#[test]
fn selection_node_rphast_budgets_abort_and_car_costs_eligibility() {
    let mut g = adversarial_graph(0xB0D6_E727, 8);
    // Mark edge 0 as CAR_ENDS_FWD (one direction ends-only, reverse public) in car area 1.
    let mut car_ways = g.car_ways.to_vec();
    car_ways[0].fwd = 40;
    car_ways[0].bwd = 40;
    car_ways[0].flags = CAR_ENDS_FWD;
    g.car_ways = keep(car_ways);
    g.car_ends = keep(vec![[0, 1]]);
    g.car_roads = true;

    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());

    // 1. NodeRphastQuery work budget & max_settled enforcement.
    let bike_m = Metric::lazy(&g, Params::builtin("direct", None).unwrap());
    let pot = Potentials::customize(h.clone(), &j, &direction_weights(&bike_m, true), Encoding::F32);
    let node_targets: Vec<u32> = (0..12).collect();
    let node_sel = NodeTargetSelection::new(&pot, &node_targets);
    let mut nq = NodeRphastQuery::default();

    let zero_ctrl = SearchControl {
        max_settled: 0,
        ..SearchControl::default()
    };
    assert_eq!(
        nq.many_to_many_seeds_controlled(&pot, &node_sel, &[&[(0, 0.0)]], &zero_ctrl).unwrap_err(),
        SearchStopped::Exhausted
    );

    let tight_work = SearchControl {
        work: Arc::new(WorkBudget::new(3)),
        ..SearchControl::default()
    };
    assert_eq!(
        nq.many_to_many_seeds_controlled(&pot, &node_sel, &[&[(0, 0.0)], &[(1, 0.0)], &[(2, 0.0)], &[(3, 0.0)]], &tight_work)
            .unwrap_err(),
        SearchStopped::Exhausted
    );
    assert_eq!(tight_work.work.used(), 3);

    // Run uncontrolled and confirm compact ScratchRankMap footprint (far below a single 32 KiB page per rank block).
    let _ = nq.many_to_many(&pot, &node_sel, &[0, 1, 2, 3, 4]);
    assert!(nq.bytes() < 64 * 1024, "NodeRphastQuery scratch unexpectedly large: {} bytes", nq.bytes());

    // 2. TurnTableTargetSelection::new cancellation, max_settled, WorkBudget, and with_abort.
    let bike_p = Params::builtin("direct", None).unwrap();
    let bike_tt = build_turn_table(&g, h.clone(), down.clone(), "direct", &bike_p, true);
    let dsts: Vec<Snap> = (1..12u32).map(|e| at(&g, e, 0.5)).collect();

    let cancelled = SearchControl::default();
    cancelled.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        TurnTableTargetSelection::new(&bike_tt, &g, &bike_m, &dsts, &cancelled).err(),
        Some(SearchStopped::Cancelled)
    );

    let parent = SearchControl::default();
    let abort = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let aborted = parent.with_abort(abort);
    assert_eq!(
        TurnTableTargetSelection::new(&bike_tt, &g, &bike_m, &dsts, &aborted).err(),
        Some(SearchStopped::Cancelled)
    );
    assert!(
        !parent.cancelled.load(std::sync::atomic::Ordering::Relaxed),
        "with_abort must never mutate parent cancelled flag"
    );

    let tight_sel_budget = SearchControl {
        work: Arc::new(WorkBudget::new(2)),
        ..SearchControl::default()
    };
    assert_eq!(
        TurnTableTargetSelection::new(&bike_tt, &g, &bike_m, &dsts, &tight_sel_budget).err(),
        Some(SearchStopped::Exhausted)
    );
    assert_eq!(tight_sel_budget.work.used(), 2);

    let full_ctrl = SearchControl::request();
    let sel = TurnTableTargetSelection::new(&bike_tt, &g, &bike_m, &dsts, &full_ctrl).unwrap();
    assert!(sel.setup_work() > 0);
    assert_eq!(full_ctrl.work.used(), sel.setup_work());

    // 3. TurnTableRphastQuery::one_to_many_costs car ends-only eligibility.
    let car_p = Params::builtin("car", None).unwrap();
    let car_tt = build_turn_table(&g, h, down, "car", &car_p, true);
    let car_m = Metric::lazy(&g, car_p).with_turn_table(Some(car_tt.clone()));
    let ends_src = at(&g, 0, 0.8);
    let ends_dst_same_edge_rev = at(&g, 0, 0.2); // reverse direction is public, but edge 0 is in car_ends!
    let pub_dst = at(&g, 2, 0.5);
    let car_dsts = [ends_dst_same_edge_rev, pub_dst];
    let car_sel = TurnTableTargetSelection::new(&car_tt, &g, &car_m, &car_dsts, &SearchControl::unlimited()).unwrap();
    let mut rphast = TurnTableRphastQuery::default();
    let mut costs = [0.0f32; 2];

    // Ineligible src (on CAR_ENDS_FWD edge 0) -> ALL costs must be INF, even same-edge reverse!
    rphast.one_to_many_costs(&car_tt, &g, &car_m, &car_sel, &ends_src, &mut costs);
    assert!(!costs[0].is_finite(), "ineligible src same-edge must return INF, got {}", costs[0]);
    assert!(!costs[1].is_finite(), "ineligible src must return INF, got {}", costs[1]);

    // Eligible src -> ineligible dst returns INF, eligible dst returns finite cost.
    let pub_src = at(&g, 1, 0.5);
    rphast.one_to_many_costs(&car_tt, &g, &car_m, &car_sel, &pub_src, &mut costs);
    assert!(!costs[0].is_finite(), "ineligible dst must return INF, got {}", costs[0]);
    assert!(costs[1].is_finite(), "eligible public pair must return finite cost");
}

/// Differential verification of `SharedForwardQuery::many_to_one`,
/// `many_to_one_bounded`, and `one_to_many_bounded` against `one_to_many`,
/// including alternating reuse on one pooled scratch instance, same-edge,
/// unreachable island, tight cost bounds, and `max_cost = 0`.
#[test]
fn shared_many_to_one_and_bounded_match_one_to_many() {
    let g = adversarial_graph(0xD370_0257_CAFE, 10);
    let j = Junctions::of(&g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());

    let mut rng = Rng(0xDE70_0123);
    let ne = g.n_edges() as u32;
    let dst = at(&g, rng.next(ne.saturating_sub(2)), rng.frac());
    let mut srcs: Vec<Snap> = (0..18).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    srcs.push(at(&g, dst.edge, (dst.frac + 0.25).min(0.95)));
    srcs.push(at(&g, dst.edge, (dst.frac - 0.25).max(0.05)));
    srcs.push(dst);
    srcs.push(at(&g, ne - 1, 0.5)); // island

    let control = SearchControl::default();
    let mut q = SharedForwardQuery::default();
    let mut q_o2m = SharedForwardQuery::default();

    for (name, perfect) in [("direct", true), ("safer", true), ("safer", false), ("walk-direct", true), ("car", true)] {
        let mut p = Params::builtin(name, None).unwrap();
        p.sides = false;
        let tt = build_turn_table(&g, h.clone(), down.clone(), name, &p, perfect);
        let m = Metric::lazy(&g, p).with_turn_table(Some(tt.clone()));

        let mut want = vec![MatrixCell::Unreachable; srcs.len()];
        let mut single = [MatrixCell::Unreachable; 1];
        for (i, src) in srcs.iter().enumerate() {
            q_o2m.one_to_many(&tt, &g, &m, src, std::slice::from_ref(&dst), &control, &mut single).unwrap();
            want[i] = single[0];
        }

        // Unbounded many_to_one (alternating with one_to_many on `q`).
        let mut got = vec![MatrixCell::Unreachable; srcs.len()];
        q.many_to_one(&tt, &g, &m, &srcs, &dst, &control, &mut got).unwrap();
        for (i, (&g_cell, &w_cell)) in got.iter().zip(&want).enumerate() {
            match (g_cell, w_cell) {
                (
                    MatrixCell::Reached {
                        cost: c1,
                        distance: d1,
                        duration: t1,
                    },
                    MatrixCell::Reached {
                        cost: c2,
                        distance: d2,
                        duration: t2,
                    },
                ) => {
                    let tol = (c2.abs() * 1e-4).max(1e-3);
                    assert!((c1 - c2).abs() <= tol, "{name} src {i}: cost {c1} vs {c2}");
                    assert!((d1 - d2).abs() <= 0.1, "{name} src {i}: dist {d1} vs {d2}");
                    assert!((t1 - t2).abs() <= 0.1, "{name} src {i}: dur {t1} vs {t2}");
                }
                (MatrixCell::Unreachable, MatrixCell::Unreachable) => {}
                (MatrixCell::Fallback(_), MatrixCell::Fallback(_)) => {}
                _ => panic!("{name} src {i}: mismatch got={g_cell:?} want={w_cell:?}"),
            }
        }

        // Bounded many_to_one and one_to_many across tight and zero cutoffs.
        let finite_costs: Vec<f32> = want
            .iter()
            .filter_map(|c| match *c {
                MatrixCell::Reached { cost, .. } if cost > 0.0 => Some(cost),
                _ => None,
            })
            .collect();
        let median = if finite_costs.is_empty() {
            10.0
        } else {
            let mut s = finite_costs.clone();
            s.sort_by(f32::total_cmp);
            s[s.len() / 2]
        };
        for max_cost in [0.0f32, median * 0.5, median, median * 1.5] {
            let mut b_m2o = vec![MatrixCell::Unreachable; srcs.len()];
            q.many_to_one_bounded(&tt, &g, &m, &srcs, &dst, max_cost, &control, &mut b_m2o).unwrap();
            let mut b_o2m = vec![MatrixCell::Unreachable; srcs.len()];
            q.one_to_many_bounded(&tt, &g, &m, &dst, &srcs, max_cost, &control, &mut b_o2m).unwrap();
            let mut full_o2m = vec![MatrixCell::Unreachable; srcs.len()];
            q_o2m.one_to_many(&tt, &g, &m, &dst, &srcs, &control, &mut full_o2m).unwrap();

            for i in 0..srcs.len() {
                match want[i] {
                    MatrixCell::Reached { cost, .. } if cost < max_cost * (1.0 - 1e-5) - 1e-5 => match b_m2o[i] {
                        MatrixCell::Reached { cost: gc, .. } => {
                            assert!(
                                (gc - cost).abs() <= (cost * 1e-4).max(1e-3),
                                "{name} m2o bound={max_cost} src {i}: {gc} vs {cost}"
                            );
                        }
                        other => panic!("{name} m2o bound={max_cost} src {i}: expected Reached({cost}), got {other:?}"),
                    },
                    MatrixCell::Reached { cost, .. } if cost > max_cost * (1.0 + 1e-5) + 1e-5 => {
                        assert_eq!(
                            b_m2o[i],
                            MatrixCell::Unreachable,
                            "{name} m2o bound={max_cost} src {i}: cost={cost} should be pruned"
                        );
                    }
                    _ => {}
                }
                match full_o2m[i] {
                    MatrixCell::Reached { cost, .. } if cost < max_cost * (1.0 - 1e-5) - 1e-5 => match b_o2m[i] {
                        MatrixCell::Reached { cost: gc, .. } => {
                            assert!(
                                (gc - cost).abs() <= (cost * 1e-4).max(1e-3),
                                "{name} o2m bound={max_cost} dst {i}: {gc} vs {cost}"
                            );
                        }
                        other => panic!("{name} o2m bound={max_cost} dst {i}: expected Reached({cost}), got {other:?}"),
                    },
                    MatrixCell::Reached { cost, .. } if cost > max_cost * (1.0 + 1e-5) + 1e-5 => {
                        assert_eq!(
                            b_o2m[i],
                            MatrixCell::Unreachable,
                            "{name} o2m bound={max_cost} dst {i}: cost={cost} should be pruned"
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}
