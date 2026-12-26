use sidewinder_core::car::{CAR_ENDS_ONLY, CarWay};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_FOOT};
use sidewinder_core::hierarchy::turn_table::{self, Outcome};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, weights};
use sidewinder_core::kinds::{BUSY, MODERATE, N_BLOCKS_BIKE, N_BLOCKS_CAR, N_CAR_BAN, N_PRIVATE_BIKE, N_SIGNALS, N_TURN_BAN, N_VIA_BAN, RoadClass};
use sidewinder_core::plan::capped;
use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay, View};
use sidewinder_core::search::Search;
use sidewinder_core::test_support::{Network, at, close, street, unsided, validate};
use sidewinder_core::via_bans;
use std::path::PathBuf;
use std::sync::Arc;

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

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sw-tt-test-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Builds a rich adversarial graph: jittered grid + diagonals + busy roads +
/// signals + one-way streets + parallel edges + self-loop + barriers + explicit
/// 1-junction turn bans + disconnected island + car ways.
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
            // One-way street (forward only)
            s.way.flags = W_BIKE | W_BIKE_FWD | W_FOOT;
            bwd_kmh = 0;
        } else if roll == 4 {
            // One-way street (backward only)
            s.way.flags = W_BIKE | W_BIKE_BWD | W_FOOT;
            fwd_kmh = 0;
        } else if roll == 5 && !force_parallel {
            // Bike/foot path (unusable by car)
            s.way.road_class = RoadClass::Cycleway as u8;
            fwd_kmh = 0;
            bwd_kmh = 0;
        }
        if force_parallel {
            // Make parallel edge slightly curved and slower/faster so both edges matter.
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

    // Add a self-loop cul-de-sac stretch on an interior node.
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

    // Disconnected island.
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
    g.car_ways = keep(car_ways);

    // Add 1-junction turn bans on ~15% of interior nodes (including forcing P-turns!).
    let mut node_flags: Vec<u32> = g.node_flags.to_vec();
    let mut turn_bans: Vec<[u32; 2]> = Vec::new();
    let mut car_turn_bans: Vec<[u32; 2]> = Vec::new();
    for v in 0..(side * side) {
        let arcs = g.out_arcs(v);
        if arcs.len() >= 3 && rng.next(5) == 0 {
            let a = arcs[rng.next(arcs.len() as u32) as usize];
            let b = arcs[rng.next(arcs.len() as u32) as usize];
            if a != b {
                turn_bans.push([a ^ 1, b]);
                car_turn_bans.push([a ^ 1, b]);
                node_flags[v as usize] |= u32::from(N_TURN_BAN | N_CAR_BAN);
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
    g.graph_id = graph::compute_graph_id(&g);
    g
}

fn build_pool_with_tt(g: &Graph, dir: &std::path::Path, profiles: &[&str], perfect_prune: bool) -> Arc<Pool> {
    let j = Junctions::of(g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &order).unwrap();
    let down = h.down();
    let hier_path = dir.join("test.swmap.hier");
    let meta = serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(g) });
    h.write(&hier_path, &meta).unwrap();
    let id = h.id();

    for &name in profiles {
        let p = Params::builtin(name, None).unwrap();
        let wp = weights::Profile::of(g, name, &p);
        let wc = weights::customize(g, &h, &down, &wp);
        weights::write(&weights::path_for(&hier_path, &wp), g, &id, &wp, &wc, &serde_json::json!({})).unwrap();

        if let Some(tp) = turn_table::Profile::of(g, name, &p) {
            let tc = turn_table::customize_with(g, &h, &down, &tp, perfect_prune, &|| false).unwrap();
            turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &serde_json::json!({})).unwrap();
        }
    }
    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused files: {:?}", pool.refused);
    Arc::new(pool)
}

#[test]
fn randomized_differential_parity_all_modes_and_pruning() {
    let profiles = ["direct", "safer", "explore", "walk-direct", "car"];
    let mut total_checked = 0usize;
    let mut total_found = 0usize;

    for perfect_prune in [false, true] {
        for seed in [101u64, 202, 303] {
            let g = adversarial_graph(seed, 8);
            let dir = scratch_dir(&format!("rand-{seed}-{perfect_prune}"));
            let pool = build_pool_with_tt(&g, &dir, &profiles, perfect_prune);
            let mut rng = Rng(seed * 997 + 17);
            let ne = g.n_edges() as u32;

            for &name in &profiles {
                let raw_p = Params::builtin(name, None).unwrap();
                if raw_p.sides {
                    assert!(pool.turn_table_for(&g, &raw_p).is_none(), "sided walk {name} must not match unsided turn-table");
                }
                let p = unsided(raw_p);
                let m_base = Metric::lazy(&g, p.clone());
                let tt = pool.turn_table_for(&g, &p).expect("turn table loaded");
                let m_tt = m_base.clone().with_turn_table(Some(tt));
                let mut s_astar = Search::new(&g);
                let mut s_tt = Search::new(&g);

                // 100 random OD pairs + explicit same-edge pairs per (seed, profile, pruning).
                for i in 0..100 {
                    let (ea, eb) = if i < 12 {
                        let e = rng.next(ne);
                        (e, e)
                    } else {
                        (rng.next(ne), rng.next(ne))
                    };
                    let (fa, fb) = if i < 4 { (0.5, 0.5) } else { (rng.frac(), rng.frac()) };
                    let sa = at(&g, ea, fa);
                    let sb = at(&g, eb, fb);

                    let want = s_astar.route(&g, &m_base, &sa, &sb);
                    let got = s_tt.route(&g, &m_tt, &sa, &sb);
                    assert_eq!(
                        s_tt.last_turn_table,
                        Outcome::Used,
                        "seed={seed} perfect={perfect_prune} profile={name} i={i}: unexpected outcome {:?}",
                        s_tt.last_turn_table
                    );

                    match (want, got) {
                        (None, None) => {}
                        (Some(w), Some(gt)) => {
                            total_found += 1;
                            if !m_base.is_car() {
                                validate(&g, &m_base, &sa, &sb, &gt);
                            }
                            let ctx = format!("seed={seed} perfect={perfect_prune} profile={name} i={i} ({ea}@{fa:.3}->{eb}@{fb:.3})");
                            close(f64::from(gt.weight), f64::from(w.weight), &ctx);
                        }
                        (w, gt) => panic!(
                            "reachability mismatch seed={seed} perfect={perfect_prune} profile={name} i={i}: astar={} tt={}",
                            w.is_some(),
                            gt.is_some()
                        ),
                    }
                    total_checked += 1;
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    assert!(total_checked >= 3000, "checked {total_checked}");
    assert!(total_found > 1500, "found {total_found}");
}

#[test]
fn via_ban_triggers_exact_fallback() {
    // 0 --e0-- 1 --e1-- 2 --e2-- 3  (straight fast path, banned by via_ban [e0 -> e1 -> e2])
    //          |                 |
    //          +--e3-- 4 --e4----+  (detour around the via-ban)
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_980_000, 380_010_000],
    ]);
    net.edge(0, 1); // e0 (de 0, 1)
    net.edge(1, 2); // e1 (de 2, 3)
    net.edge(2, 3); // e2 (de 4, 5)
    net.edge(1, 4); // e3 (de 6, 7)
    net.edge(4, 2); // e4 (de 8, 9)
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
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("viaban");
    let pool = build_pool_with_tt(&g, &dir, &["direct"], true);
    let p = Params::builtin("direct", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));

    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // 0 -> 3 hits the via-ban [0, 2, 4] -> must fall back and take the detour via node 4!
    let sa = at(&g, 0, 0.2);
    let sb = at(&g, 2, 0.8);
    let want = s_astar.route(&g, &m_base, &sa, &sb).expect("detour exists");
    let got = s_tt.route(&g, &m_tt, &sa, &sb).expect("detour via fallback");
    assert_eq!(s_tt.last_turn_table, Outcome::ViaBanFallback);
    assert_eq!(got.settled, s_tt.settled, "Found.settled must match Search.settled on fallback");
    assert!(
        got.settled > want.settled,
        "fallback telemetry must include TT-CCH settles ({} vs {})",
        got.settled,
        want.settled
    );
    close(f64::from(got.weight), f64::from(want.weight), "via-ban detour cost");
    assert_eq!(got.des, want.des);

    // Reverse 3 -> 0 does NOT hit the via-ban -> must use Turn-Table CCH directly!
    let want_rev = s_astar.route(&g, &m_base, &sb, &sa).expect("reverse exists");
    let got_rev = s_tt.route(&g, &m_tt, &sb, &sa).expect("reverse via tt");
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    close(f64::from(got_rev.weight), f64::from(want_rev.weight), "non-banned reverse");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn private_streets_never_entered_unless_opened() {
    // Public outer loop 0 - 1 - 2 - 3 (long) vs private shortcut 1 - 4 - 2 (short, gated at node 1 & 2).
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_960_000, 380_000_000],
        [-899_980_000, 380_001_000],
        [-899_980_000, 380_020_000],
    ]);
    net.edge(0, 1); // e0 public
    net.edge(2, 3); // e1 public
    net.edge(1, 5); // e2 public long detour
    net.edge(5, 2); // e3 public long detour
    // e4, e5: private shortcut through node 4 (closed by default, opened in area 1).
    let s4 = net.edge(1, 4);
    s4.way.flags = 0;
    s4.way.foot = 0;
    let s5 = net.edge(4, 2);
    s5.way.flags = 0;
    s5.way.foot = 0;
    net.flags[1] |= N_PRIVATE_BIKE;
    let mut g = net.build();

    let open_way = |way: u32| RiderWay {
        way,
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: W_BIKE | W_BIKE_FWD | W_BIKE_BWD,
        foot: 0,
        foot_priority: 0,
        flags3: 0,
        _pad: [0; 3],
    };
    g.rider_ways = keep(vec![open_way(4), open_way(5)]);
    g.bike_ends = keep(vec![[4, 1], [5, 1]]);
    let mut bits = vec![0u32; 2];
    bits[0] |= (1 << 4) | (1 << 5);
    g.rider_end_bits = keep(bits);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("private-rider");
    let pool = build_pool_with_tt(&g, &dir, &["direct"], true);
    let p = Params::builtin("direct", None).unwrap();
    let m_public = Metric::lazy(&g, p.clone()).with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // Public-to-public (e0 -> e1): MUST NOT enter private edges 4 or 5!
    let sa = at(&g, 0, 0.5);
    let sb = at(&g, 1, 0.5);
    let want_pub = s_astar.route(&g, &Metric::lazy(&g, p.clone()), &sa, &sb).unwrap();
    let got_pub = s_tt.route(&g, &m_public, &sa, &sb).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert!(!got_pub.des.iter().any(|&de| (de >> 1) == 4 || (de >> 1) == 5));
    close(f64::from(got_pub.weight), f64::from(want_pub.weight), "public-only avoids private");

    // Leg ending inside private area 1 (e0 -> e4): view opens area 1 -> must fall back to A* and succeed!
    let sc = at(&g, 4, 0.5);
    let view = View::for_leg(&m_public, sa.edge, sc.edge).expect("opens area 1");
    let m_opened = m_public.with_rider_view(view);
    let want_open = s_astar
        .route(
            &g,
            &Metric::lazy(&g, p.clone()).with_rider_view(View::for_leg(&m_public, sa.edge, sc.edge).unwrap()),
            &sa,
            &sc,
        )
        .unwrap();
    let got_open = s_tt.route(&g, &m_opened, &sa, &sc).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Ineligible);
    close(f64::from(got_open.weight), f64::from(want_open.weight), "opened private leg");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_ends_only_and_shut_in_soundness() {
    // Public outer loop 0-1-5-2-3 vs private ends-only shortcut 1-4-2; plus shut-in public spur 6-4.
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_960_000, 380_000_000],
        [-899_980_000, 380_001_000],
        [-899_980_000, 380_020_000],
        [-899_980_000, 379_995_000],
    ]);
    net.edge(0, 1); // e0 public
    net.edge(2, 3); // e1 public
    net.edge(1, 5); // e2 public long
    net.edge(5, 2); // e3 public long
    net.edge(1, 4); // e4 CAR_ENDS_ONLY
    net.edge(4, 2); // e5 CAR_ENDS_ONLY
    net.edge(6, 4); // e6 public spur shut in behind private edges e4, e5!
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[4, 1], [5, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-ends");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // Public-to-public (e0 -> e1): must stay on public outer loop, NEVER enter e4/e5!
    let sa = at(&g, 0, 0.5);
    let sb = at(&g, 1, 0.5);
    let want_pub = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
    let got_pub = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert!(!got_pub.des.iter().any(|&de| (de >> 1) == 4 || (de >> 1) == 5));
    close(f64::from(got_pub.weight), f64::from(want_pub.weight), "car public avoids ends-only");

    // End in car_ends (e0 -> e4): must fall back to A* and reach e4!
    let sc = at(&g, 4, 0.5);
    let want_priv = s_astar.route(&g, &m_base, &sa, &sc).unwrap();
    let got_priv = s_tt.route(&g, &m_tt, &sa, &sc).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Ineligible);
    close(f64::from(got_priv.weight), f64::from(want_priv.weight), "car ends-only destination");

    // Shut-in public spur (e6 -> e1): no public path, shut_in opens area 1 -> falls back cleanly!
    let sd = at(&g, 6, 0.5);
    let want_shut = s_astar.route(&g, &m_base, &sd, &sb).unwrap();
    let got_shut = s_tt.route(&g, &m_tt, &sd, &sb).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::NoPublicRoute);
    assert_eq!(got_shut.settled, s_tt.settled);
    assert!(got_shut.settled > want_shut.settled, "NoPublicRoute fallback must include TT-CCH settles");
    close(f64::from(got_shut.weight), f64::from(want_shut.weight), "car shut-in fallback");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn high_degree_wide_ports_and_detour_cap_parity() {
    // Central hub (node 0) with 20 spokes -> exercises WIDE_PORT escape (> 15 ports)!
    let mut nodes = vec![[-900_000_000, 380_000_000]];
    for i in 0..20 {
        let ang = (i as f64) * std::f64::consts::TAU / 20.0;
        nodes.push([-900_000_000 + (ang.cos() * 4000.0) as i32, 380_000_000 + (ang.sin() * 4000.0) as i32]);
    }
    let mut net = Network::new(&nodes);
    for i in 1..=20u32 {
        let s = net.edge(0, i);
        if i % 4 == 0 {
            s.way.road_class = RoadClass::Primary as u8;
            s.way.level = BUSY;
        }
        // Connect outer ring too.
        let next = if i == 20 { 1 } else { i + 1 };
        let r = net.edge(i, next);
        r.way = street();
    }
    let g = net.build();

    let dir = scratch_dir("wide-hub");
    let pool = build_pool_with_tt(&g, &dir, &["safer", "direct"], true);
    let p_safer = Params::builtin("safer", None).unwrap();
    let tt_safer = pool.turn_table_for(&g, &p_safer).expect("safer turn table");
    assert!(tt_safer.counts().wide_ports > 0, "20-spoke hub should exercise WIDE_PORT escapes");
    let m_base = Metric::lazy(&g, p_safer.clone());
    let m_tt = m_base.clone().with_potential(pool.potential_for(&g, &p_safer)).with_turn_table(Some(tt_safer));

    let mut s_base = Search::new(&g);
    let mut s_tt = Search::new(&g);

    for (ea, eb) in [(0u32, 20u32), (4, 32), (8, 36), (2, 26)] {
        let sa = at(&g, ea, 0.5);
        let sb = at(&g, eb, 0.5);
        let (r_base, _) = capped(&mut s_base, &g, &m_base, &sa, &sb, |q| Box::new(Metric::lazy(&g, q))).unwrap();
        let (r_tt, _) = capped(&mut s_tt, &g, &m_tt, &sa, &sb, |q| {
            let pot = pool.potential_for(&g, &q);
            let tt = pool.turn_table_for(&g, &q);
            Box::new(Metric::lazy(&g, q).with_potential(pot).with_turn_table(tt))
        })
        .unwrap();
        close(f64::from(r_tt.weight), f64::from(r_base.weight), "wide-hub detour_cap parity");
        close(r_tt.distance, r_base.distance, "wide-hub distance parity");
    }

    // Wrong graph must refuse the .tt sidecars cleanly.
    let other = adversarial_graph(777, 4);
    let hier_path = dir.join("test.swmap.hier");
    assert!(Pool::load(&hier_path, &other).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p_turn_revisiting_junction_and_self_loop_unpack_exactly() {
    // 4-way junction at node 1 with a No-Left-Turn ban from West (0->1) to North (1->2).
    // Going straight East (1->3), looping around block 3->4->5->3 or 3->4->1,
    // returning to 1 from South (4->1) or East (3->1) and heading North (1->2)
    // forces visiting junction 1 TWICE (a P-turn)!
    let mut net = Network::new(&[
        [-900_010_000, 380_000_000], // 0: West
        [-900_000_000, 380_000_000], // 1: Center (No-Left-Turn W->N)
        [-900_000_000, 380_010_000], // 2: North
        [-899_990_000, 380_000_000], // 3: East
        [-899_990_000, 379_990_000], // 4: SE
        [-900_000_000, 379_990_000], // 5: South
    ]);
    net.edge(0, 1); // e0: W-Center
    net.edge(1, 2); // e1: Center-N
    net.edge(1, 3); // e2: Center-E
    net.edge(3, 4); // e3: E-SE
    net.edge(4, 5); // e4: SE-S
    net.edge(5, 1); // e5: S-Center
    // Also add a self-loop cul-de-sac on node 2 so a trip starting on e1 going North
    // with u_turn=INF can loop at node 2 and return South on e1!
    let p2 = net.nodes[2];
    let sl = net.edge(2, 2); // e6: self-loop at node 2
    sl.shape = vec![p2, [p2[0] + 400, p2[1]], [p2[0] + 400, p2[1] + 400], p2];
    let mut g = net.build();

    // Ban direct turn from e0 (de=0, W->Center) onto e1 (de=2, Center->N) at node 1.
    let mut flags = g.node_flags.to_vec();
    flags[1] |= u32::from(N_TURN_BAN);
    g.node_flags = keep(flags);
    g.turn_bans = keep(vec![[0, 2]]);
    g.graph_id = graph::compute_graph_id(&g);

    for perfect_prune in [false, true] {
        let dir = scratch_dir(&format!("pturn-{perfect_prune}"));
        let pool = build_pool_with_tt(&g, &dir, &["direct"], perfect_prune);
        let p = Params::builtin("direct", None).unwrap(); // u_turn = INF!
        let tt = pool.turn_table_for(&g, &p).unwrap();
        assert!(tt.counts().loop_nodes > 0, "expected lower-loop overrides for P-turn/self-loop");

        let m_base = Metric::lazy(&g, p.clone());
        let m_tt = m_base.clone().with_turn_table(Some(tt));
        let mut s_astar = Search::new(&g);
        let mut s_tt = Search::new(&g);

        // Case A: W -> N must perform a P-turn visiting node 1 twice!
        let sa = at(&g, 0, 0.2);
        let sb = at(&g, 1, 0.8);
        let want = s_astar.route(&g, &m_base, &sa, &sb).expect("P-turn exists");
        let got = s_tt.route(&g, &m_tt, &sa, &sb).expect("P-turn via tt");
        assert_eq!(s_tt.last_turn_table, Outcome::Used);
        assert!(got.des.len() >= 6, "expected P-turn loop edges, got {:?}", got.des);
        validate(&g, &m_base, &sa, &sb, &got);
        close(f64::from(got.weight), f64::from(want.weight), "P-turn cost");

        // Case B: on e1 (one-way? no, two-way) from e1@0.8 going North to e1@0.2 going South
        // via self-loop if e1 is one-way? Wait: on e6 self-loop, test arriving at node 2 and turning around.
        // Force a self-loop traversal: start on e1 (going North) and end on e0 (going West) with a turn ban on e1_bwd?
        // Simpler: start at e6@0.2 -> e6@0.8 and e0@0.5 -> e6@0.5!
        let sc = at(&g, 6, 0.5);
        let want_sl = s_astar.route(&g, &m_base, &sa, &sc).expect("route to self-loop");
        let got_sl = s_tt.route(&g, &m_tt, &sa, &sc).expect("route to self-loop via tt");
        assert_eq!(s_tt.last_turn_table, Outcome::Used);
        validate(&g, &m_base, &sa, &sc, &got_sl);
        close(f64::from(got_sl.weight), f64::from(want_sl.weight), "self-loop target cost");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Every corrupt/malformed `.tt` structure must be rejected by
/// `turn_table::load` with `Err(...)` and zero panics.
#[test]
fn corrupt_tt_files_rejected_without_panic() {
    use sidewinder_core::hierarchy::turn_table::Customized;
    use std::sync::OnceLock;

    // Graph with >= 2 loop nodes (so loop_nodes sorting & loop_first monotonicity can be tested)
    // and multiple arcs with entries.
    let mut net = Network::new(&[
        [-900_020_000, 380_000_000], // 0
        [-900_010_000, 380_000_000], // 1: P-turn A
        [-900_010_000, 380_010_000], // 2
        [-900_000_000, 380_000_000], // 3
        [-900_000_000, 379_990_000], // 4
        [-900_010_000, 379_990_000], // 5
        [-899_990_000, 380_000_000], // 6: P-turn B
        [-899_990_000, 380_010_000], // 7
        [-899_980_000, 380_000_000], // 8
        [-899_980_000, 379_990_000], // 9
        [-899_990_000, 379_990_000], // 10
    ]);
    net.edge(0, 1);
    net.edge(1, 2);
    net.edge(1, 3);
    net.edge(3, 4);
    net.edge(4, 5);
    net.edge(5, 1);
    net.edge(3, 6);
    net.edge(6, 7);
    net.edge(6, 8);
    net.edge(8, 9);
    net.edge(9, 10);
    net.edge(10, 6);
    let p2 = net.nodes[2];
    let sl2 = net.edge(2, 2);
    sl2.shape = vec![p2, [p2[0] + 400, p2[1]], [p2[0] + 400, p2[1] + 400], p2];
    let p7 = net.nodes[7];
    let sl7 = net.edge(7, 7);
    sl7.shape = vec![p7, [p7[0] + 400, p7[1]], [p7[0] + 400, p7[1] + 400], p7];
    let mut g = net.build();
    let mut flags = g.node_flags.to_vec();
    flags[1] |= u32::from(N_TURN_BAN);
    flags[6] |= u32::from(N_TURN_BAN);
    g.node_flags = keep(flags);
    g.turn_bans = keep(vec![[0, 2]]);
    g.graph_id = graph::compute_graph_id(&g);

    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 2,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
    let down = Arc::new(h.down());
    let id = h.id();
    let p = Params::builtin("direct", None).unwrap();
    let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();

    let dir = scratch_dir("corrupt-tt");
    let make_base = || turn_table::customize_with(&g, &h, &down, &tp, true, &|| false).unwrap();

    let check_rejected = |label: &str, mutate: &dyn Fn(&mut Customized)| {
        let mut c = make_base();
        mutate(&mut c);
        let path = dir.join(format!("{label}.tt"));
        turn_table::write(&path, &g, &id, &tp, &c, &serde_json::json!({})).unwrap();
        let res = turn_table::load(&path, &g, &id, h.clone(), Some(down.clone()), Arc::new(OnceLock::new()));
        assert!(res.is_err(), "corruption case `{label}` must be rejected by io::load");
    };

    // Baseline valid file loads cleanly.
    let base = make_base();
    assert!(base.loop_nodes.len() >= 2, "test graph needs >= 2 loop nodes, got {}", base.loop_nodes.len());
    assert!(base.up_weights.len() >= 2 && base.down_weights.len() >= 2);
    let ok_path = dir.join("valid.tt");
    turn_table::write(&ok_path, &g, &id, &tp, &base, &serde_json::json!({})).unwrap();
    turn_table::load(&ok_path, &g, &id, h.clone(), Some(down.clone()), Arc::new(OnceLock::new())).unwrap();

    // 1. Non-monotonic up_node_first / down_node_first.
    check_rejected("nonmono_up_node_first", &|c| {
        let idx = (1..c.up_node_first.len() - 1).find(|&i| c.up_node_first[i] > 0).unwrap();
        c.up_node_first[idx] = c.up_node_first[idx + 1] + 1;
    });
    check_rejected("nonmono_down_node_first", &|c| {
        let idx = (1..c.down_node_first.len() - 1).find(|&i| c.down_node_first[i] > 0).unwrap();
        c.down_node_first[idx] = c.down_node_first[idx + 1] + 1;
    });

    // 2. LONG_ARC with empty long table (up & down).
    check_rejected("up_long_arc_empty_table", &|c| {
        c.up_arc_len[0] = u8::MAX;
        c.up_long.clear();
    });
    check_rejected("down_long_arc_empty_table", &|c| {
        c.down_arc_len[0] = u8::MAX;
        c.down_long.clear();
    });

    // 3. Unsorted / missing / under-length / unused long table entries.
    check_rejected("up_long_unsorted", &|c| {
        let a0 = 0usize;
        let a1 = 1usize;
        c.up_arc_len[a0] = u8::MAX;
        c.up_arc_len[a1] = u8::MAX;
        c.up_long = vec![[a1 as u32, 255], [a0 as u32, 255]];
    });
    check_rejected("up_long_missing_second", &|c| {
        c.up_arc_len[0] = u8::MAX;
        c.up_arc_len[1] = u8::MAX;
        c.up_long = vec![[0, 255]];
    });
    check_rejected("up_long_len_under_255", &|c| {
        c.up_arc_len[0] = u8::MAX;
        c.up_long = vec![[0, 254]];
    });
    check_rejected("up_long_unused_entry", &|c| {
        c.up_long = vec![[0, 255]];
    });

    // 4. WIDE_PORT with empty wide table (up & down), missing, unsorted, unused.
    check_rejected("up_wide_port_empty_table", &|c| {
        c.up_ports[0] = u8::MAX;
        c.up_wide.clear();
    });
    check_rejected("down_wide_port_empty_table", &|c| {
        c.down_ports[0] = u8::MAX;
        c.down_wide.clear();
    });
    check_rejected("up_wide_missing_second", &|c| {
        c.up_ports[0] = u8::MAX;
        c.up_ports[1] = u8::MAX;
        c.up_wide = vec![[0, 0]];
    });
    check_rejected("up_wide_unsorted", &|c| {
        c.up_ports[0] = u8::MAX;
        c.up_ports[1] = u8::MAX;
        c.up_wide = vec![[1, 0], [0, 0]];
    });
    check_rejected("up_wide_unused_entry", &|c| {
        c.up_wide = vec![[0, 0]];
    });

    // 5. Out-of-bounds inline ports, wide ports, and loop ports.
    check_rejected("up_inline_port_oob", &|c| {
        c.up_ports[0] = (14u8 << 4) | 14u8;
    });
    check_rejected("down_inline_port_oob", &|c| {
        c.down_ports[0] = (14u8 << 4) | 14u8;
    });
    check_rejected("up_wide_port_oob", &|c| {
        c.up_ports[0] = u8::MAX;
        c.up_wide = vec![[0, 99u32 << 16]];
    });
    check_rejected("down_wide_port_oob", &|c| {
        c.down_ports[0] = u8::MAX;
        c.down_wide = vec![[0, 99u32]];
    });
    check_rejected("loop_port_oob", &|c| {
        c.loop_entries[0].q = 99;
    });

    // 6. Unsorted/OOB loop_nodes, mismatched loop_bits, non-monotonic loop_first.
    check_rejected("loop_nodes_unsorted", &|c| {
        c.loop_nodes.swap(0, 1);
    });
    check_rejected("loop_nodes_oob", &|c| {
        let last = c.loop_nodes.len() - 1;
        c.loop_nodes[last] = g.n_nodes() as u32;
    });
    check_rejected("loop_bits_missing_bit", &|c| {
        c.loop_bits[0] = 0;
    });
    check_rejected("loop_bits_extra_bit", &|c| {
        c.loop_bits[0] ^= 1u32 << 31;
    });
    check_rejected("loop_first_nonmonotonic", &|c| {
        c.loop_first[1] = c.loop_first[2] + 1;
    });

    // 7. NaN, +INF, and negative weights across up, down, and loops.
    check_rejected("up_weight_nan", &|c| c.up_weights[0] = f32::NAN);
    check_rejected("up_weight_inf", &|c| c.up_weights[0] = f32::INFINITY);
    check_rejected("up_weight_neg", &|c| c.up_weights[0] = -0.01);
    check_rejected("down_weight_nan", &|c| c.down_weights[0] = f32::NAN);
    check_rejected("down_weight_neg", &|c| c.down_weights[0] = -1.0);
    check_rejected("loop_weight_nan", &|c| c.loop_entries[0].w = f32::NAN);
    check_rejected("loop_weight_neg", &|c| c.loop_entries[0].w = -0.5);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Exact IEEE-754 `100_010.003` Phase-2 witness-pinning regression
/// AND proof that `unpack_shortcut` / `unpack_turn_loop` reject suboptimal witnesses.
#[test]
fn phase2_witness_pinning_and_unpack_suboptimal_rejection() {
    use sidewinder_core::hierarchy::TurnTable;
    use std::sync::OnceLock;

    // Graph with explicit ranks: s_in(0) < t_out(1) < z2(2) < z(3) < x(4) < y(5) < w(6).
    // - x -> z (10.003) -> y (100_000.0) = 100_010.003_f64 -> rounds DOWN to 100_010.0_f32!
    // - x -> w (5.0) -> z (5.0) gives M_perf(x -> z) = 10.000_f64 (strictly beating 10.003).
    // - x -> z2 (10.0) -> y (100_000.0) has w1 + w2 = 100_010.0 <= bound_w, PLUS an 80 s left turn at z2!
    let mut net = Network::new(&[
        [-900_020_000, 380_000_000], // 0: s_in
        [-900_010_000, 380_000_000], // 1: x
        [-900_000_000, 380_000_000], // 2: z (collinear East)
        [-899_990_000, 380_000_000], // 3: y (collinear East)
        [-899_980_000, 380_000_000], // 4: t_out (collinear East)
        [-900_005_000, 380_000_300], // 5: w (~3 deg offset -> 0 deg turn penalty)
        [-900_000_000, 379_990_000], // 6: z2 (90 deg bend -> +80 s left turn)
    ]);
    let set_unit_speed = |s: &mut sidewinder_core::test_support::Street| {
        s.way.bike_speed_fwd = 3.6; // 1.0 m/s => weight == edge_len
        s.way.bike_speed_bwd = 3.6;
        s.way.bike_priority = 1.0;
    };
    set_unit_speed(net.edge(0, 1)); // e0: s_in - x (len 1.0)
    set_unit_speed(net.edge(1, 2)); // e1: x - z (len 10.003)
    set_unit_speed(net.edge(2, 3)); // e2: z - y (len 100_000.0)
    set_unit_speed(net.edge(3, 4)); // e3: y - t_out (len 1.0)
    set_unit_speed(net.edge(1, 5)); // e4: x - w (len 5.0)
    set_unit_speed(net.edge(5, 2)); // e5: w - z (len 5.0)
    // Shape e6 (x -> z2) and e7 (z2 -> y) so turns at x and y are straight (0 s),
    // while the turn at z2 is a sharp 90-degree turn (+80 s).
    {
        let (n1, n6) = (net.nodes[1], net.nodes[6]);
        let s6 = net.edge(1, 6);
        set_unit_speed(s6);
        s6.shape = vec![n1, [-900_005_000, 380_000_000], [-900_000_000, 379_995_000], n6];
    }
    {
        let (n6, n3) = (net.nodes[6], net.nodes[3]);
        let s7 = net.edge(6, 3);
        set_unit_speed(s7);
        s7.shape = vec![n6, [-899_995_000, 379_990_000], [-899_995_000, 380_000_000], n3];
    }
    let mut g = net.build();
    g.set_v4_edge_len(keep(vec![1.0, 10.003, 100_000.0, 1.0, 5.0, 5.0, 10.0, 100_000.0]));
    g.graph_id = graph::compute_graph_id(&g);

    let mut p = Params::builtin("direct", None).unwrap();
    p.distance_influence = 0.0;
    p.turns = true;
    p.left = 80.0;
    p.right = 80.0;
    p.sharp_extra = 0.0;
    p.u_turn = sidewinder_core::cost::INF;

    // Calibrate edge lengths so weights hit the exact IEEE-754 counterexample:
    // w(x->z) = 10.003_f32, w(z->y) = 100_000.0_f32, w(x->w) = 5.0_f32, w(w->z) = 5.0_f32,
    // w(x->z2) = 10.0_f32, w(z2->y) = 100_000.0_f32.
    {
        let probe = Metric::lazy(&g, p.clone());
        let per_m = probe.weight(2) / g.edge_len(1);
        let mut lens = vec![
            1.0 / per_m,
            10.003 / per_m,
            100_000.0 / per_m,
            1.0 / per_m,
            5.0 / per_m,
            5.0 / per_m,
            10.0 / per_m,
            100_000.0 / per_m,
        ];
        // Snap `e2 (z->y)` and `e7 (z2->y)` to exact `100_000.0_f32` weight.
        for edge in [2usize, 7] {
            g.set_v4_edge_len(keep(lens.clone()));
            while Metric::lazy(&g, p.clone()).weight((edge * 2) as u32) > 100_000.0 {
                lens[edge] = lens[edge].next_down();
                g.set_v4_edge_len(keep(lens.clone()));
            }
            while Metric::lazy(&g, p.clone()).weight((edge * 2) as u32) < 100_000.0 {
                lens[edge] = lens[edge].next_up();
                g.set_v4_edge_len(keep(lens.clone()));
            }
        }
        g.set_v4_edge_len(keep(lens));
        g.graph_id = graph::compute_graph_id(&g);
    }
    let m_check = Metric::lazy(&g, p.clone());
    assert!((m_check.weight(2) - 10.003).abs() < 1e-4, "w(x->z)={}", m_check.weight(2));
    assert!((m_check.weight(4) - 100_000.0).abs() < 1e-2, "w(z->y)={}", m_check.weight(4));
    assert_eq!(
        (f64::from(m_check.weight(2)) + f64::from(m_check.weight(4))) as f32,
        100_010.0_f32,
        "10.003 + 100_000.0 must round down in f32 to 100_010.0"
    );
    assert!(
        (m_check.weight(8) + m_check.weight(10) - 10.0).abs() < 1e-4,
        "w(x->w->z)={}",
        m_check.weight(8) + m_check.weight(10)
    );
    assert_eq!(m_check.turn(2, 4), 0.0, "x->z->y must be straight (0 turn)");
    assert_eq!(m_check.turn(8, 10), 0.0, "x->w->z must be straight (0 turn)");
    assert!(m_check.turn(12, 14) >= 75.0, "x->z2->y must pay +80 s turn at z2, got {}", m_check.turn(12, 14));
    assert!(
        (m_check.weight(12) + m_check.weight(14) - 100_010.0).abs() < 1e-2,
        "w(x->z2) + w(z2->y) = {}",
        m_check.weight(12) + m_check.weight(14)
    );

    let j = Junctions::of(&g);
    // Explicit elimination order: s_in(0), t_out(1), z2(2), z(3), x(4), y(5), w(6).
    let order = vec![0u32, 4, 6, 2, 1, 3, 5];
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());
    let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();

    // Confirm Phase-2 witness pinning preserves `e1` on `x -> z` so `e3 (x -> y)` unpacks cleanly!
    let c_pinned = turn_table::customize_with(&g, &h, &down, &tp, true, &|| false).unwrap();
    let z_rank = h.rank[2];
    let x_rank = h.rank[1];
    let zx_arc = (h.up_first[z_rank as usize]..h.up_first[z_rank as usize + 1])
        .find(|&a| h.up_head[a as usize] == x_rank)
        .expect("z -> x arc");
    assert!(
        c_pinned.down_arc_len[zx_arc as usize] > 0,
        "Phase-2 witness pinning must retain basic_down(x -> z) witness needed by x -> y"
    );

    let tt_pinned = Arc::new(TurnTable::from_customized(h.clone(), down.clone(), Arc::new(OnceLock::new()), c_pinned));
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(Some(tt_pinned));
    let sa = at(&g, 0, 0.5);
    let sb = at(&g, 3, 0.5);
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);
    let want = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
    let got = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used, "pinned witness must unpack directly without fallback");
    close(f64::from(got.weight), f64::from(want.weight), "pinned IEEE-754 witness route cost");

    // Now simulate a deleted `x -> z` witness: only `z2` (+80 s turn!) remains under `x -> y`.
    // `step_unpack_shortcut` MUST reject the +80 s witness (Outcome::UnpackFallback) and fall back
    // to A*, NEVER silently returning a suboptimal route!
    let mut c_broken = turn_table::customize_with(&g, &h, &down, &tp, true, &|| false).unwrap();
    let lo = c_broken.down_node_first[z_rank as usize] as usize;
    let mut off = lo;
    for a in h.up_first[z_rank as usize]..zx_arc {
        off += usize::from(c_broken.down_arc_len[a as usize]);
    }
    let cnt = usize::from(c_broken.down_arc_len[zx_arc as usize]);
    c_broken.down_ports.drain(off..off + cnt);
    c_broken.down_weights.drain(off..off + cnt);
    c_broken.down_arc_len[zx_arc as usize] = 0;
    for nf in &mut c_broken.down_node_first[z_rank as usize + 1..] {
        *nf -= cnt as u32;
    }
    let tt_broken = Arc::new(TurnTable::from_customized(h.clone(), down.clone(), Arc::new(OnceLock::new()), c_broken));
    let m_broken = m_base.clone().with_turn_table(Some(tt_broken));
    let got_broken = s_tt.route(&g, &m_broken, &sa, &sb).unwrap();
    assert_eq!(
        s_tt.last_turn_table,
        Outcome::UnpackFallback,
        "deleted witness with suboptimal z2 (+80 s) must trigger UnpackFallback, never silent wrong route"
    );
    close(f64::from(got_broken.weight), f64::from(want.weight), "fallback returns exact optimal route");

    // Also confirm `step_unpack_turn_loop` rejects suboptimal loop witnesses when a loop excursion is deleted.
    let mut pnet = Network::new(&[
        [-900_010_000, 380_000_000], // 0: West
        [-900_000_000, 380_000_000], // 1: Center (rank 5, P-turn)
        [-900_000_000, 380_010_000], // 2: North
        [-899_990_000, 380_000_000], // 3: East (fast loop)
        [-899_990_000, 379_990_000], // 4: SE (fast loop)
        [-900_000_000, 379_990_000], // 5: South
        [-899_980_000, 379_980_000], // 6: Far SE (slow loop)
    ]);
    pnet.edge(0, 1); // e0: W-Center
    pnet.edge(1, 2); // e1: Center-N
    pnet.edge(1, 3); // e2: Center-E
    pnet.edge(3, 4); // e3: E-SE (fast)
    pnet.edge(4, 5); // e4: SE-S (fast)
    pnet.edge(5, 1); // e5: S-Center
    pnet.edge(3, 6); // e6: E-FarSE (slow)
    pnet.edge(6, 5); // e7: FarSE-S (slow)
    let mut pg = pnet.build();
    let mut pflags = pg.node_flags.to_vec();
    pflags[1] |= u32::from(N_TURN_BAN);
    pg.node_flags = keep(pflags);
    pg.turn_bans = keep(vec![[0, 2]]);
    pg.graph_id = graph::compute_graph_id(&pg);

    let pj = Junctions::of(&pg);
    // Put node 1 (center) highest so its loop goes through lower nodes (3,4,5,6).
    let porder = vec![4u32, 6, 3, 5, 0, 2, 1];
    let ph = Arc::new(junction_hierarchy(&pj, &porder).unwrap());
    let pdown = Arc::new(ph.down());
    let pp = Params::builtin("direct", None).unwrap();
    let ptp = turn_table::Profile::of(&pg, "direct", &pp).unwrap();
    let mut pc = turn_table::customize_with(&pg, &ph, &pdown, &ptp, true, &|| false).unwrap();
    assert!(!pc.loop_entries.is_empty(), "expected P-turn loop entry");
    // Corrupt stored target_w downward (simulating a missing faster excursion witness)
    // so the remaining loop excursion strictly exceeds target_w * (1 + 1e-5) + 1e-5.
    for le in &mut pc.loop_entries {
        le.w *= 0.5;
    }
    let ptt = Arc::new(TurnTable::from_customized(ph, pdown, Arc::new(OnceLock::new()), pc));
    let pm_base = Metric::lazy(&pg, pp.clone());
    let pm_tt = pm_base.clone().with_turn_table(Some(ptt));
    let psa = at(&pg, 0, 0.2);
    let psb = at(&pg, 1, 0.8);
    let pwant = s_astar.route(&pg, &pm_base, &psa, &psb).unwrap();
    let pgot = s_tt.route(&pg, &pm_tt, &psa, &psb).unwrap();
    assert_eq!(
        s_tt.last_turn_table,
        Outcome::UnpackFallback,
        "loop unpacking exceeding target_w bound must reject and trigger UnpackFallback"
    );
    close(f64::from(pgot.weight), f64::from(pwant.weight), "loop fallback optimal route");
}

/// Determinism: Phase-2 witness pinning must produce bit-identical
/// `.tt` bytes regardless of Rayon thread count.
#[test]
fn phase2_pinning_is_bit_deterministic_across_thread_counts() {
    let g = adversarial_graph(404, 8);
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &ord).unwrap();
    let down = h.down();
    let id = h.id();
    let p = Params::builtin("safer", None).unwrap();
    let tp = turn_table::Profile::of(&g, "safer", &p).unwrap();

    let dir = scratch_dir("tt-det");
    let build_bytes = |threads: usize, tag: &str| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        let c = pool.install(|| turn_table::customize_with(&g, &h, &down, &tp, true, &|| false).unwrap());
        let path = dir.join(format!("{tag}.tt"));
        turn_table::write(&path, &g, &id, &tp, &c, &serde_json::json!({})).unwrap();
        std::fs::read(&path).unwrap()
    };
    let b1 = build_bytes(1, "t1");
    let b4 = build_bytes(4, "t4");
    assert_eq!(b1, b4, "Phase-2 witness pinning must be bit-deterministic across thread counts");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Negative `car_turn_extra`/`car_bend_extra`, `sides: true`,
/// `car_turn_per_km > 0`, and negative `car_knobs` must be rejected everywhere.
#[test]
fn negative_car_turns_sides_and_turn_per_km_rejected() {
    let mut net = Network::new(&[[-900_000_000, 380_000_000], [-899_990_000, 380_000_000], [-899_980_000, 380_000_000]]);
    net.edge(0, 1);
    net.edge(1, 2);
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        };
        g.n_ways()
    ]);
    g.graph_id = graph::compute_graph_id(&g);

    // 1. Profile::of and Metric::with_turn_table reject negative car turn params & turn_per_km > 0.
    let mut p_neg_turn = Params::builtin("car", None).unwrap();
    p_neg_turn.car_turn_extra = -2.0;
    assert!(!p_neg_turn.nonnegative_turns());
    assert!(turn_table::Profile::of(&g, "car", &p_neg_turn).is_none());

    let mut p_neg_bend = Params::builtin("car", None).unwrap();
    p_neg_bend.car_bend_extra = -1.0;
    assert!(!p_neg_bend.nonnegative_turns());
    assert!(turn_table::Profile::of(&g, "car", &p_neg_bend).is_none());

    let mut p_per_km = Params::builtin("car", None).unwrap();
    p_per_km.car_turn_per_km = 1.5;
    assert!(turn_table::Profile::of(&g, "car", &p_per_km).is_none());

    let mut p_per_km_nan = Params::builtin("car", None).unwrap();
    p_per_km_nan.car_turn_per_km = f32::NAN;
    assert!(turn_table::Profile::of(&g, "car", &p_per_km_nan).is_none());

    // Build a valid car table and verify Metric::with_turn_table refuses attaching it to invalid params.
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 2,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
    let down = Arc::new(h.down());
    let id = h.id();
    let p_car = Params::builtin("car", None).unwrap();
    let tp_car = turn_table::Profile::of(&g, "car", &p_car).unwrap();
    let tc_car = turn_table::customize(&g, &h, &down, &tp_car);
    let tt_arc = Arc::new(sidewinder_core::hierarchy::TurnTable::from_customized(
        h.clone(),
        down.clone(),
        Arc::new(std::sync::OnceLock::new()),
        tc_car,
    ));
    assert!(Metric::lazy(&g, p_neg_turn).with_turn_table(Some(tt_arc.clone())).turn_table.is_none());
    assert!(Metric::lazy(&g, p_neg_bend).with_turn_table(Some(tt_arc.clone())).turn_table.is_none());
    assert!(Metric::lazy(&g, p_per_km).with_turn_table(Some(tt_arc.clone())).turn_table.is_none());
    assert!(Metric::lazy(&g, p_per_km_nan).with_turn_table(Some(tt_arc)).turn_table.is_none());

    // 2. Pool::load refuses crafted `.tt` sidecars with `sides: true`, `car_turn_per_km > 0`,
    //    negative `car_turn_extra`, or negative `car_knobs` in their metadata key.
    let check_pool_refuses = |tag: &str, bad_profile: turn_table::Profile| {
        let dir = scratch_dir(&format!("refuse-{tag}"));
        let hier_path = dir.join("test.swmap.hier");
        h.write(&hier_path, &serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(&g) }))
            .unwrap();
        let c = turn_table::customize(&g, &h, &down, &tp_car);
        let tt_path = turn_table::path_for(&hier_path, &bad_profile);
        turn_table::write(&tt_path, &g, &id, &bad_profile, &c, &serde_json::json!({})).unwrap();
        let pool = Pool::load(&hier_path, &g).unwrap();
        assert!(pool.turn_tables.is_empty(), "{tag}: invalid .tt must not load into pool.turn_tables");
        assert_eq!(pool.refused.len(), 1, "{tag}: expected 1 refusal, got {:?}", pool.refused);
        // Refused `.tt` must not leave an initialized inverse rank table behind.
        assert_eq!(pool.order_bytes(), 0, "{tag}: refused .tt must leave order_bytes == 0");
        let _ = std::fs::remove_dir_all(&dir);
    };

    let mut sided_walk = Params::builtin("walk-direct", None).unwrap();
    sided_walk.sides = true;
    check_pool_refuses(
        "sides-true",
        turn_table::Profile {
            name: "walk-direct".into(),
            params: sided_walk,
            car_knobs: None,
            parametric: None,
        },
    );

    let mut car_per_km = Params::builtin("car", None).unwrap();
    car_per_km.car_turn_per_km = 2.0;
    check_pool_refuses(
        "car-turn-per-km",
        turn_table::Profile {
            name: "car".into(),
            params: car_per_km,
            car_knobs: Some(*sidewinder_core::car::knobs()),
            parametric: None,
        },
    );

    let mut car_neg_extra = Params::builtin("car", None).unwrap();
    car_neg_extra.car_turn_extra = -1.0;
    check_pool_refuses(
        "car-neg-extra",
        turn_table::Profile {
            name: "car".into(),
            params: car_neg_extra,
            car_knobs: Some(*sidewinder_core::car::knobs()),
            parametric: None,
        },
    );

    let mut bad_knobs = *sidewinder_core::car::knobs();
    bad_knobs.turn = -1.0;
    check_pool_refuses(
        "car-neg-knobs",
        turn_table::Profile {
            name: "car".into(),
            params: p_car,
            car_knobs: Some(bad_knobs),
            parametric: None,
        },
    );
}

/// `unpack_turn_loop` must not skip a strict lower-loop override
/// whose saving over `raw_direct` is smaller than `1e-6` relative.
#[test]
fn unpack_turn_loop_does_not_skip_sub_1e6_strict_override() {
    // 0 -- 1 -- 2 with a direct turn 0->1->2 costing ~100.0 s (left = 100.0)
    // and a tiny self-loop/detour via lower node 3 costing 99.99995 s (< 100.0,
    // within 5e-7 relative!). With the old 1e-6 skip threshold, `unpack_turn_loop`
    // returned Ok(()) without emitting the loop edges, leaving direct turn (100.0).
    let mut net = Network::new(&[
        [-900_010_000, 380_000_000], // 0: West
        [-900_000_000, 380_000_000], // 1: Center
        [-900_000_000, 380_010_000], // 2: North (left turn from West = +100.0 s)
    ]);
    let set_unit = |s: &mut sidewinder_core::test_support::Street| {
        s.way.bike_speed_fwd = 3.6;
        s.way.bike_speed_bwd = 3.6;
        s.way.bike_priority = 1.0;
    };
    set_unit(net.edge(0, 1)); // e0: W-Center
    set_unit(net.edge(1, 2)); // e1: Center-N
    // Self-loop at Center: leaves straight East (0 s turn from West), returns from South (0 s turn to North)!
    {
        let n1 = net.nodes[1];
        let sl = net.edge(1, 1); // e2: self-loop
        set_unit(sl);
        sl.shape = vec![
            n1,
            [-899_995_000, 380_000_000], // leave East (straight from West -> 0 s turn)
            [-899_995_000, 379_995_000],
            [-900_000_000, 379_995_000], // return from South (straight to North -> 0 s turn)
            n1,
        ];
    }
    let mut g = net.build();
    let mut p = Params::builtin("direct", None).unwrap();
    p.distance_influence = 0.0;
    p.turns = true;
    p.left = 100.0;
    p.right = 100.0;
    p.sharp_extra = 0.0;

    // Calibrate self-loop length so `weight(e2_fwd)` is strictly cheaper than
    // `raw_turn = m.turn(0, 2)` by < 1e-6 relative (~2 ULPs).
    let probe = Metric::lazy(&g, p.clone());
    let raw_turn = probe.turn(0, 2);
    assert!(raw_turn.is_finite() && raw_turn >= 50.0, "expected large left turn, got {raw_turn}");
    let per_m = probe.weight(4) / g.edge_len(2);
    let mut loop_len = raw_turn / per_m;
    g.set_v4_edge_len(keep(vec![10.0, 10.0, loop_len]));
    while Metric::lazy(&g, p.clone()).weight(4) >= raw_turn {
        loop_len = loop_len.next_down();
        g.set_v4_edge_len(keep(vec![10.0, 10.0, loop_len]));
    }
    let loop_w = Metric::lazy(&g, p.clone()).weight(4);
    assert!(
        loop_w < raw_turn && (f64::from(raw_turn) - f64::from(loop_w)) / f64::from(raw_turn) < 1e-6,
        "loop_w={loop_w} raw_turn={raw_turn}"
    );
    g.graph_id = graph::compute_graph_id(&g);

    let j = Junctions::of(&g);
    let h = Arc::new(junction_hierarchy(&j, &[0, 2, 1]).unwrap());
    let down = Arc::new(h.down());
    let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();
    let tc = turn_table::customize(&g, &h, &down, &tp);
    let arcs_1 = g.out_arcs(1);
    let p_in = arcs_1.iter().position(|&a| a == 1).unwrap() as u16;
    let q_out = arcs_1.iter().position(|&a| a == 2).unwrap() as u16;
    assert!(
        tc.loop_entries.iter().any(|le| le.p == p_in && le.q == q_out && le.w < raw_turn),
        "strict sub-1e-6 self-loop override for ({p_in}, {q_out}) must be recorded: {:?}",
        tc.loop_entries
    );
    let tt = Arc::new(sidewinder_core::hierarchy::TurnTable::from_customized(
        h,
        down,
        Arc::new(std::sync::OnceLock::new()),
        tc,
    ));

    let m_base = Metric::lazy(&g, p);
    let m_tt = m_base.clone().with_turn_table(Some(tt));
    let sa = at(&g, 0, 0.5);
    let sb = at(&g, 1, 0.5);
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);
    let want = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
    let got = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert!(want.des.iter().any(|&de| (de >> 1) == 2), "A* should take strict self-loop");
    assert_eq!(got.des, want.des, "strict sub-1e-6 loop override must unpack the self-loop edge");
}

/// Deep elimination tree (3,000+ levels) unpacks iteratively on a
/// 512 KiB thread stack without stack overflow.
#[test]
fn deep_elimination_tree_unpacks_on_small_stack() {
    use sidewinder_core::hierarchy::TurnTable;
    use std::sync::OnceLock;

    const N: usize = 3200;
    let nodes: Vec<[i32; 2]> = (0..N).map(|i| [-900_000_000 + i as i32 * 100, 380_000_000]).collect();
    let mut net = Network::new(&nodes);
    for i in 0..N - 1 {
        net.edge(i as u32, (i + 1) as u32);
    }
    let g = net.build();

    // Sequential contraction order `0, 1, ..., N - 1` produces a path elimination tree
    // of depth `N - 1 = 3,199` (a single shortcut from 0..N-1 unpacks 3,199 levels deep!).
    let j = Junctions::of(&g);
    let order: Vec<u32> = (0..N as u32).collect();
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = Arc::new(h.down());
    let p = Params::builtin("direct", None).unwrap();
    let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();
    let tc = turn_table::customize(&g, &h, &down, &tp);
    let tt = Arc::new(TurnTable::from_customized(h, down, Arc::new(OnceLock::new()), tc));

    let g_ref = Box::leak(Box::new(g));
    let handle = std::thread::Builder::new()
        .name("small-stack-unpack".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let m_base = Metric::lazy(g_ref, p);
            let m_tt = m_base.clone().with_turn_table(Some(tt));
            let sa = at(g_ref, 0, 0.2);
            let sb = at(g_ref, (N - 2) as u32, 0.8);
            let mut s_astar = Search::new(g_ref);
            let mut s_tt = Search::new(g_ref);
            let want = s_astar.route(g_ref, &m_base, &sa, &sb).unwrap();
            let got = s_tt.route(g_ref, &m_tt, &sa, &sb).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used);
            assert_eq!(got.des.len(), N - 1);
            close(f64::from(got.weight), f64::from(want.weight), "deep chain cost");
        })
        .unwrap();
    handle.join().expect("deep iterative unpack must not overflow 512 KiB stack");
}

/// Compact `RankMap` query workspace memory & eager `pool.order`
/// initialization with accurate `order_bytes()` / `bytes()` reporting.
#[test]
fn query_memory_compact_and_order_eagerly_loaded() {
    let g = adversarial_graph(505, 10);
    let dir = scratch_dir("mem-order");
    let pool = build_pool_with_tt(&g, &dir, &["safer"], true);

    // `pool.order` must already be initialized right after `Pool::load`,
    // and reported in `order_bytes()` / `bytes()`.
    assert!(pool.order.get().is_some(), "pool.order must be eagerly initialized when .tt files load");
    assert!(pool.order_bytes() >= g.n_nodes() * 4);
    assert!(pool.bytes() >= pool.order_bytes() + pool.turn_tables[0].table.bytes());
    assert_eq!(pool.turn_tables[0].table.order_bytes(), pool.order_bytes());

    // TT-CCH queries keep compact hash-table memory (~64-128 KiB, never megabytes of Pages).
    let p = Params::builtin("safer", None).unwrap();
    let tt = pool.turn_table_for(&g, &p).unwrap();
    let m_tt = Metric::lazy(&g, p).with_turn_table(Some(tt));
    let mut s = Search::new(&g);
    let sa = at(&g, 0, 0.3);
    let sb = at(&g, (g.n_edges() / 2) as u32, 0.7);
    let _ = s.route(&g, &m_tt, &sa, &sb);
    assert_eq!(s.last_turn_table, Outcome::Used);
    assert!(
        s.bytes() < 256 * 1024,
        "compact TT-CCH Search should stay under 256 KiB, got {} bytes",
        s.bytes()
    );
    s.trim();
    assert!(s.bytes() < 256 * 1024);

    // Without `.tt` files, `pool.order` stays unallocated (0 bytes).
    let dir_no_tt = scratch_dir("no-tt-order");
    let j = Junctions::of(&g);
    let ord = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &ord).unwrap();
    let hier_path = dir_no_tt.join("test.swmap.hier");
    h.write(&hier_path, &serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(&g) }))
        .unwrap();
    let pool_no_tt = Pool::load(&hier_path, &g).unwrap();
    assert!(pool_no_tt.order.get().is_none());
    assert_eq!(pool_no_tt.order_bytes(), 0);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_no_tt);
}

#[test]
fn car_enclave_single_boundary_driveway_and_same_enclave() {
    // Public road 0-1-2-3 with a single-boundary dead-end private driveway 1-4-5.
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_990_000, 380_002_000],
        [-899_990_000, 380_004_000],
    ]);
    net.edge(0, 1); // e0 public
    net.edge(1, 2); // e1 public
    net.edge(2, 3); // e2 public
    net.edge(1, 4); // e3 CAR_ENDS_ONLY (area 1)
    net.edge(4, 5); // e4 CAR_ENDS_ONLY (area 1)
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[3, 1], [4, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-driveway");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let pub_a = at(&g, 0, 0.4);
    let pub_b = at(&g, 2, 0.6);
    let priv_1 = at(&g, 3, 0.5);
    let priv_2 = at(&g, 4, 0.7);
    let priv_2_back = at(&g, 4, 0.2);

    for (label, s, d) in [
        ("src private -> dst public", &priv_2, &pub_b),
        ("src public -> dst private", &pub_a, &priv_2),
        ("same enclave multi-edge", &priv_1, &priv_2),
        ("same enclave reverse multi-edge", &priv_2, &priv_1),
        ("same private edge fwd", &priv_2_back, &priv_2),
        ("same private edge rev", &priv_2, &priv_2_back),
    ] {
        let want = s_astar.route(&g, &m_base, s, d).unwrap();
        let got = s_tt.route(&g, &m_tt, s, d).unwrap();
        assert_eq!(s_tt.last_turn_table, Outcome::Used, "{label}");
        assert_eq!(got.des, want.des, "{label}: edge path mismatch");
        close(f64::from(got.weight), f64::from(want.weight), label);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_single_public_edge_bridge_between_two_driveways() {
    // Two separate single-boundary driveways (area 1 at node 1, area 2 at node 2)
    // joined by ONE public edge e1 (1-2).
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_990_000, 380_002_000],
        [-899_980_000, 380_002_000],
    ]);
    net.edge(0, 1); // e0 public
    net.edge(1, 2); // e1 public (bridge)
    net.edge(2, 3); // e2 public
    net.edge(1, 4); // e3 area 1
    net.edge(2, 5); // e4 area 2
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[3, 1], [4, 2]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-bridge");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let s = at(&g, 3, 0.5);
    let d = at(&g, 4, 0.5);
    let want = s_astar.route(&g, &m_base, &s, &d).unwrap();
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "single-public-edge bridge");

    // Also test public -> single-pub -> private and reverse.
    for (label, a, b) in [
        ("private -> pub(e1)", at(&g, 3, 0.5), at(&g, 1, 0.6)),
        ("pub(e1) -> private", at(&g, 1, 0.4), at(&g, 4, 0.5)),
    ] {
        let want = s_astar.route(&g, &m_base, &a, &b).unwrap();
        let got = s_tt.route(&g, &m_tt, &a, &b).unwrap();
        assert_eq!(s_tt.last_turn_table, Outcome::Used, "{label}");
        assert_eq!(got.des, want.des, "{label}");
        close(f64::from(got.weight), f64::from(want.weight), label);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_c_shaped_compound_matches_astar_adversarial() {
    // Adversarial C-shaped compound (area 1) with 3 boundary junctions (v1, v2, v3):
    //   src is on arm 1 (e5: 4-1).
    //   Inside C: arm 1 -> arm 2 (e6: 4-5) is very SLOW (5 km/h over a long detour).
    //   Public highway bridge v1 -> v2 (e1: 1-2) is FAST (120 km/h).
    //   Inside C: arm 2 -> arm 3 (e8: 5-6) is a FAST shortcut (120 km/h).
    //   Public loop v2 -> v3 (e2: 2-7, e3: 7-3) is a huge SLOW detour (10 km/h).
    //   dst is past v3 on public edge e4 (3-8).
    // Optimal route MUST leave C at v1, take fast public highway v1->v2, RE-ENTER C
    // at v2, shortcut through C to v3, and exit to dst!
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1 (v1)
        [-899_980_000, 380_000_000], // 2 (v2)
        [-899_970_000, 380_000_000], // 3 (v3)
        [-899_990_000, 380_001_000], // 4 (arm 1)
        [-899_980_000, 380_001_000], // 5 (arm 2)
        [-899_970_000, 380_001_000], // 6 (arm 3)
        [-899_975_000, 379_990_000], // 7 (slow public detour)
        [-899_960_000, 380_000_000], // 8 (dst)
    ]);
    net.edge(0, 1); // e0 public
    net.edge(1, 2); // e1 public fast bridge
    net.edge(2, 7); // e2 public slow detour
    net.edge(7, 3); // e3 public slow detour
    net.edge(3, 8); // e4 public dst
    net.edge(4, 1); // e5 priv arm 1 -> v1
    net.edge(4, 5); // e6 priv slow internal arm 1 -> arm 2
    net.edge(2, 5); // e7 priv v2 -> arm 2
    net.edge(5, 6); // e8 priv fast internal arm 2 -> arm 3
    net.edge(6, 3); // e9 priv arm 3 -> v3
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 120,
            bwd: 120,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 100,
            bwd: 100,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 5,
            bwd: 5,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 120,
            bwd: 120,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 120,
            bwd: 120,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 120,
            bwd: 120,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[5, 1], [6, 1], [7, 1], [8, 1], [9, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-c-shape");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let s = at(&g, 5, 0.2);
    let d = at(&g, 4, 0.8);
    let want = s_astar.route(&g, &m_base, &s, &d).unwrap();
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    // Prove the optimal route actually re-enters C (uses e1 public bridge AND e8 private shortcut).
    assert!(want.des.iter().any(|&de| de >> 1 == 1), "must take fast public bridge e1");
    assert!(want.des.iter().any(|&de| de >> 1 == 8), "must re-enter C to take fast shortcut e8");
    assert_eq!(s_tt.last_turn_table, Outcome::Ineligible, "3-boundary C-shape must fall back safely");
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "C-shaped compound parity");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_single_boundary_turn_ban_bypass_falls_back_safely() {
    // Public T-junction at node 1 with a car turn ban e0 -> e1, plus a private
    // parking lot loop 1-3-4-1 that legally bypasses the ban.
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1 (single boundary junction)
        [-899_980_000, 380_000_000], // 2
        [-899_991_000, 380_001_000], // 3
        [-899_989_000, 380_001_000], // 4
    ]);
    net.edge(0, 1); // e0 public
    net.edge(1, 2); // e1 public
    net.edge(1, 3); // e2 priv (area 1)
    net.edge(3, 4); // e3 priv (area 1)
    net.edge(4, 1); // e4 priv (area 1)
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[2, 1], [3, 1], [4, 1]]);
    let mut flags = g.node_flags.to_vec();
    flags[1] |= u32::from(sidewinder_core::kinds::N_CAR_BAN);
    g.node_flags = keep(flags);
    g.car_turn_bans = keep(vec![[0, 2]]); // ban e0 fwd -> e1 fwd at node 1
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-turn-ban-bypass");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // Start inside the lot (e3) and go to e1: public ban e0->e1 makes the loop
    // bypass strictly better than direct banned turn e0->e1!
    let s = at(&g, 3, 0.5);
    let d = at(&g, 1, 0.7);
    let want = s_astar.route(&g, &m_base, &s, &d).unwrap();
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Ineligible);
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "single-boundary turn ban bypass");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_via_ban_spanning_boundary_falls_back_safely() {
    // Public 0-1-2 with a dead-end private driveway e2 (1-3) and a car via-way
    // ban forbidding e2_rev -> e1_fwd? Better: 0-1-2-3 with e3 (2-4) private and
    // a 3-edge via-ban (e3_bwd, e2_bwd, e0_bwd) = Wait, simpler:
    // 0 -> 1 (e0 pub), 1 -> 2 (e1 pub), 2 -> 3 (e2 pub), 1 -> 4 (e3 priv, area 1).
    // Ban the 3-edge sequence [e3_bwd, e1_fwd, e2_fwd] (leaving driveway onto e1 then e2).
    // Also add an alternative public route 1 -> 5 (e4 pub) -> 3 (e5 pub).
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1
        [-899_980_000, 380_000_000], // 2
        [-899_970_000, 380_000_000], // 3
        [-899_990_000, 380_002_000], // 4 (private end)
        [-899_980_000, 379_995_000], // 5 (alt route)
    ]);
    net.edge(0, 1); // e0 pub
    net.edge(1, 2); // e1 pub
    net.edge(2, 3); // e2 pub
    net.edge(1, 4); // e3 priv (area 1)
    net.edge(1, 5); // e4 pub alt
    net.edge(5, 3); // e5 pub alt
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[3, 1]]);
    let clone_e1_fwd = (g.n_edges() * 2) as u32;
    let e3_bwd = 3 * 2 + 1;
    let e1_fwd = 2;
    let e2_fwd = 2 * 2;
    let mut flags = g.node_flags.to_vec();
    flags[1] |= u32::from(sidewinder_core::kinds::N_CAR_BAN);
    flags[2] |= u32::from(sidewinder_core::kinds::N_CAR_BAN);
    g.node_flags = keep(flags);
    g.car_via_states = keep(vec![e1_fwd]);
    g.car_via_turns = keep(vec![[e3_bwd, e1_fwd, clone_e1_fwd], [clone_e1_fwd, e2_fwd, graph::NONE]]);
    g.car_via_back = keep(vec![[e3_bwd, clone_e1_fwd]]);
    g.car_via_clones = keep(vec![[e1_fwd, clone_e1_fwd]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-via-ban");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let s = at(&g, 3, 0.5);
    let d = at(&g, 2, 0.8);
    let want = s_astar.route(&g, &m_base, &s, &d).unwrap();
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    assert!(
        matches!(s_tt.last_turn_table, Outcome::Ineligible | Outcome::ViaBanFallback),
        "unexpected outcome {:?}",
        s_tt.last_turn_table
    );
    assert!(!got.des.iter().any(|&de| de >> 1 == 1), "must obey 3-edge via-ban");
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "enclave via-ban fallback");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_unreachable_one_way_private_end() {
    // Public road 0-1-2, plus a one-way private driveway e2 (1 -> 3 only, no way back).
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_002_000],
    ]);
    net.edge(0, 1); // e0 pub
    net.edge(1, 2); // e1 pub
    net.edge(1, 3); // e2 priv one-way in
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 0,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[2, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-oneway");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // Out of the trapped one-way driveway: unreachable in both A* and TT-CCH!
    let s = at(&g, 2, 0.5);
    let d = at(&g, 1, 0.5);
    assert!(s_astar.route(&g, &m_base, &s, &d).is_none());
    assert!(s_tt.route(&g, &m_tt, &s, &d).is_none());
    assert_eq!(s_tt.last_turn_table, Outcome::Used);

    // Into the trapped one-way driveway: reachable via TT-CCH!
    let want = s_astar.route(&g, &m_base, &d, &s).unwrap();
    let got = s_tt.route(&g, &m_tt, &d, &s).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "into one-way private driveway");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_two_boundary_destination_street() {
    // Public outer loop 0-1-4-2-3 with a 2-exit `access=destination` street e4 (1-2).
    // Even though `direct = 20 s` U-turn at junction 1 exceeds a single public edge's
    // duration, bounded public Dijkstra proves no public turnaround beats the U-turn!
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1 (v1)
        [-899_980_000, 380_000_000], // 2 (v2)
        [-899_970_000, 380_000_000], // 3
        [-899_985_000, 380_010_000], // 4 (north public loop)
    ]);
    net.edge(0, 1); // e0 pub
    net.edge(2, 3); // e1 pub
    net.edge(1, 4); // e2 pub loop
    net.edge(4, 2); // e3 pub loop
    net.edge(1, 2); // e4 CAR_ENDS_ONLY (area 1)
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[4, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-two-boundary");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let s = at(&g, 4, 0.5);
    let pub_l = at(&g, 0, 0.2);
    let pub_r = at(&g, 1, 0.8);
    for (label, a, b) in [
        ("dest street -> pub left", &s, &pub_l),
        ("dest street -> pub right", &s, &pub_r),
        ("pub left -> dest street", &pub_l, &s),
        ("pub right -> dest street", &pub_r, &s),
    ] {
        let want = s_astar.route(&g, &m_base, a, b).unwrap();
        let got = s_tt.route(&g, &m_tt, a, b).unwrap();
        assert_eq!(s_tt.last_turn_table, Outcome::Used, "{label}");
        assert_eq!(got.des, want.des, "{label}");
        close(f64::from(got.weight), f64::from(want.weight), label);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_three_boundary_slow_plaza_dominated_by_public() {
    // 3-boundary private plaza (area 1) whose internal roads are slow (10 km/h)
    // while the outer public ring (1-2-3) is fast (80 km/h).
    // `public_dominates_enclave` proves NO excursion through the plaza beats the
    // public ring, so TT-CCH answers directly with `Outcome::Used`!
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1 (v1)
        [-899_980_000, 380_000_000], // 2 (v2)
        [-899_970_000, 380_000_000], // 3 (v3)
        [-899_960_000, 380_000_000], // 4
        [-899_980_000, 380_002_000], // 5 (plaza center)
    ]);
    net.edge(0, 1); // e0 pub
    net.edge(1, 2); // e1 pub fast
    net.edge(2, 3); // e2 pub fast
    net.edge(3, 4); // e3 pub
    net.edge(1, 5); // e4 priv slow
    net.edge(2, 5); // e5 priv slow
    net.edge(3, 5); // e6 priv slow
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[4, 1], [5, 1], [6, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-slow-plaza");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let a = at(&g, 0, 0.2);
    let b = at(&g, 5, 0.5);
    let c = at(&g, 3, 0.8);
    for (label, s, d) in [("pub -> plaza", &a, &b), ("plaza -> pub", &b, &c)] {
        let want = s_astar.route(&g, &m_base, s, d).unwrap();
        let got = s_tt.route(&g, &m_tt, s, d).unwrap();
        assert_eq!(s_tt.last_turn_table, Outcome::Used, "{label}");
        assert_eq!(got.des, want.des, "{label}");
        close(f64::from(got.weight), f64::from(want.weight), label);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_case_iii_public_loop_through_car_ban_node() {
    // Regression test (Critical #1):
    // 2-boundary `access=destination` street e0 (1-2, area 1) with:
    // - A tiny, very fast public turnaround loop at node 1: 1 -> 4 -> 5 -> 1
    //   (total cost < 20 s U-turn!), passing through node 4 which carries
    //   `N_CAR_BAN` for an unrelated pair ban on a dead-end spur 4-6.
    // - Skipping `N_CAR_BAN` in `bounded_public_arrivals` would hide the legal
    //   public loop and falsely certify Case III.
    // - A slow outer public road 2 -> 7 -> 1 forces any car on e0 heading to 1
    //   to turn around at 1; the fast loop through node 4 strictly beats a 20 s
    //   U-turn at 1 and re-enters e0!
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0 (unused stub west of 1)
        [-899_990_000, 380_000_000], // 1 (v1)
        [-899_980_000, 380_000_000], // 2 (v2)
        [-899_970_000, 380_000_000], // 3 (dst east of v2)
        [-899_990_500, 380_000_500], // 4 (N_CAR_BAN node on fast public loop)
        [-899_989_500, 380_000_500], // 5 (fast public loop)
        [-899_991_000, 380_001_000], // 6 (unrelated spur for pair ban)
        [-899_985_000, 379_980_000], // 7 (slow public bypass 1-7-2)
    ]);
    net.edge(1, 2); // e0 CAR_ENDS_ONLY (area 1)
    net.edge(2, 3); // e1 pub dst
    net.edge(1, 4); // e2 pub one-way loop (1->4)
    net.edge(4, 5); // e3 pub one-way loop (4->5)
    net.edge(5, 1); // e4 pub one-way loop (5->1)
    net.edge(4, 6); // e5 pub unrelated spur
    net.edge(1, 7); // e6 pub slow bypass
    net.edge(7, 2); // e7 pub slow bypass
    net.edge(0, 1); // e8 pub west stub
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 140,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 140,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 140,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 20,
            bwd: 20,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 20,
            bwd: 20,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[0, 1]]);
    let mut flags = g.node_flags.to_vec();
    flags[4] |= u32::from(N_CAR_BAN);
    g.node_flags = keep(flags);
    // Unrelated pair ban e2_fwd (4) -> e5_fwd (10) at node 4 (does NOT block e2_fwd -> e3_fwd!).
    g.car_turn_bans = keep(vec![[4, 10]]);
    // Also populate car_via_turns so `m.has_via_bans()` is true (making this test
    // strictly fail if `bounded_public_arrivals` skips `N_CAR_BAN` when via-bans exist).
    g.car_via_turns = keep(vec![[4, 10, graph::NONE]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-case-iii-ban");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    assert!(m_base.has_via_bans(), "test precondition: metric must have via-bans enabled");
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    // Confirm Case III loop (e2->e3->e4) is genuinely legal and cheaper than a 20 s U-turn.
    let mut c_loop = m_base.turn(1, 4) + m_base.weight(4) + m_base.turn(4, 6) + m_base.weight(6) + m_base.turn(6, 8) + m_base.weight(8) + m_base.turn(8, 0);
    assert!(c_loop.is_finite());
    c_loop = c_loop.min(f32::MAX);
    assert!(
        c_loop < m_base.turn(1, 0),
        "test precondition: public loop ({c_loop}) through N_CAR_BAN node 4 must beat direct U-turn ({})",
        m_base.turn(1, 0)
    );

    let s = at(&g, 0, 0.5);
    let d = at(&g, 1, 0.8);
    for (label, a, b) in [("e0 -> e1", &s, &d), ("e1 -> e0", &d, &s)] {
        let want = s_astar.route(&g, &m_base, a, b).unwrap();
        let got = s_tt.route(&g, &m_tt, a, b).unwrap();
        assert_eq!(
            s_tt.last_turn_table,
            Outcome::Ineligible,
            "{label}: Case III must see public loop through N_CAR_BAN node 4 and refuse certification"
        );
        assert_eq!(got.des, want.des, "{label}: path mismatch");
        close(f64::from(got.weight), f64::from(want.weight), label);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_public_shut_in_pocket_opens_extra_area() {
    // Regression test (Critical #2):
    // `src` is on a PUBLIC one-way edge e0 (0->1, area_of == None) whose only
    // exit is through private area 1 (e1: 1->2), so `car::Ends::from(m, e0)`
    // opens area 1 via `shut_in`!
    // `dst` is in a separate private area 2 (e3: 3->4), connected by public e2 (2->3).
    // `Ends::at(g, e0, e3) == {2}`, while `Ends::of(m, e0, e3) == {1, 2}`!
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000], // 0
        [-899_990_000, 380_000_000], // 1
        [-899_980_000, 380_000_000], // 2
        [-899_970_000, 380_000_000], // 3
        [-899_960_000, 380_000_000], // 4
    ]);
    net.edge(0, 1); // e0 public one-way into area 1
    net.edge(1, 2); // e1 CAR_ENDS_ONLY (area 1)
    net.edge(2, 3); // e2 public
    net.edge(3, 4); // e3 CAR_ENDS_ONLY (area 2)
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[1, 1], [3, 2]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-shut-in-extra");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_base = Metric::lazy(&g, p.clone());
    let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_astar = Search::new(&g);
    let mut s_tt = Search::new(&g);

    let s = at(&g, 0, 0.5);
    let d = at(&g, 3, 0.5);
    let want = s_astar.route(&g, &m_base, &s, &d).unwrap();
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Ineligible, "shut_in extra area must fall back to A*");
    assert_eq!(got.des, want.des);
    close(f64::from(got.weight), f64::from(want.weight), "public shut-in pocket -> area 2");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn car_enclave_respects_search_control_and_charges_settled() {
    // Regression test (Major #4):
    // Enclave preparation must obey `SearchControl` cancellation/budget and
    // charge its Dijkstra pops to `settled`.
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_002_000],
        [-899_990_000, 380_004_000],
    ]);
    net.edge(0, 1); // e0 pub
    net.edge(1, 2); // e1 pub
    net.edge(1, 3); // e2 priv (area 1)
    net.edge(3, 4); // e3 priv (area 1)
    let mut g = net.build();
    g.car_ways = keep(vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g.car_ends = keep(vec![[2, 1], [3, 1]]);
    g.graph_id = graph::compute_graph_id(&g);

    let dir = scratch_dir("car-enclave-control");
    let pool = build_pool_with_tt(&g, &dir, &["car"], true);
    let p = Params::builtin("car", None).unwrap();
    let m_tt = Metric::lazy(&g, p.clone()).with_turn_table(pool.turn_table_for(&g, &p));
    let mut s_tt = Search::new(&g);

    let s = at(&g, 3, 0.5);
    let d = at(&g, 1, 0.5);

    // Normal run must charge enclave Dijkstra pops into `settled`.
    let got = s_tt.route(&g, &m_tt, &s, &d).unwrap();
    assert_eq!(s_tt.last_turn_table, Outcome::Used);
    assert!(got.settled > 0, "enclave preparation must charge settled work");

    // Exhausted budget must stop cleanly inside enclave preparation.
    let mut s_capped = Search::new(&g);
    s_capped.control = sidewinder_core::search::SearchControl::unlimited().shared(1);
    assert!(s_capped.route(&g, &m_tt, &s, &d).is_none());
    assert_eq!(s_capped.stopped, Some(sidewinder_core::search::SearchStopped::Exhausted));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires local .swmap graph via SIDEWINDER_BENCH_GRAPH"]
fn missouri_car_private_tt_parity_and_bench() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{self, turn_table};
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};
    use std::time::Instant;

    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH to .swmap path"));
    let hier_path = PathBuf::from(format!("{}.hier", graph_path.display()));
    let tt_path = std::env::temp_dir().join(format!("sidewinder_car_private_test_{}.tt", std::process::id()));

    let g = Box::leak(Box::new(graph::load(&graph_path).expect("load missouri.swmap")));
    let h_loaded = hierarchy::load_verified(&hier_path, g).expect("load missouri.swmap.hier");
    let hierarchy_id = h_loaded.id().to_string();
    let h = Arc::new(h_loaded.hierarchy);
    let down = Arc::new(h.down());
    let p = Params::builtin("car", None).unwrap();
    let prof = turn_table::Profile::of(g, "car", &p).unwrap();

    let t_build = Instant::now();
    let tt = if tt_path.exists() {
        let loaded = turn_table::load_verified(&tt_path, g, &hierarchy_id, h.clone(), Some(down.clone()), Arc::new(OnceLock::new())).unwrap();
        loaded.table
    } else {
        let c = turn_table::customize(g, &h, &down, &prof);
        turn_table::write(&tt_path, g, &hierarchy_id, &prof, &c, &serde_json::json!({})).unwrap();
        Arc::new(turn_table::TurnTable::from_customized(h.clone(), down.clone(), Arc::new(OnceLock::new()), c))
    };
    eprintln!("TT ready in {:.2}s ({:.1} MB)", t_build.elapsed().as_secs_f64(), tt.bytes() as f64 / 1e6);

    // Collect car_ends edges with at least one usable direction.
    let priv_edges: Vec<u32> = g
        .car_ends
        .iter()
        .map(|r| r[0])
        .filter(|&e| sidewinder_core::car::usable(g, e * 2) || sidewinder_core::car::usable(g, e * 2 + 1))
        .collect();
    let pub_edges: Vec<u32> = (0..g.n_edges() as u32)
        .filter(|&e| sidewinder_core::car::area_of(g, e).is_none() && (sidewinder_core::car::usable(g, e * 2) || sidewinder_core::car::usable(g, e * 2 + 1)))
        .collect();
    eprintln!("Missouri usable car_ends edges: {}, public edges: {}", priv_edges.len(), pub_edges.len());

    let m_base = Metric::lazy(g, p.clone());
    let m_tt = m_base.clone().with_turn_table(Some(tt));
    let mut s_astar = Search::new(g);
    let mut s_tt = Search::new(g);

    // Deterministic LCG over 300 private-end trips (100 priv->pub, 100 pub->priv, 100 priv->priv).
    let mut rng = 0x5EED_1234_ABCD_9876u64;
    let mut next = || {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        rng >> 32
    };

    let n_trips = 300usize;
    let measure = |des: &[u32], src: &sidewinder_core::search::Snap, dst: &sidewinder_core::search::Snap| -> (f64, f64) {
        if des.len() == 1 {
            let de = des[0];
            let s = if de & 1 == 0 { dst.frac - src.frac } else { src.frac - dst.frac };
            return (f64::from(g.edge_len((de >> 1) as usize)) * s, f64::from(m_base.seconds(de)) * s);
        }
        let s0 = if des[0] & 1 == 0 { 1.0 - src.frac } else { src.frac };
        let mut dist = f64::from(g.edge_len((des[0] >> 1) as usize)) * s0;
        let mut secs = f64::from(m_base.seconds(des[0])) * s0;
        let last = des.len() - 1;
        for i in 0..last {
            secs += f64::from(m_base.turn(des[i], des[i + 1]));
            if i + 1 < last {
                dist += f64::from(g.edge_len((des[i + 1] >> 1) as usize));
                secs += f64::from(m_base.seconds(des[i + 1]));
            }
        }
        let sk = if des[last] & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
        dist += f64::from(g.edge_len((des[last] >> 1) as usize)) * sk;
        secs += f64::from(m_base.seconds(des[last])) * sk;
        (dist, secs)
    };
    let mut used = 0usize;
    let mut ineligible = 0usize;
    let mut via_fb = 0usize;
    let mut no_pub_fb = 0usize;
    let mut unpack_fb = 0usize;
    let mut t_astar_used = 0.0f64;
    let mut t_tt_used = 0.0f64;
    let mut t_astar_all = 0.0f64;
    let mut t_tt_all = 0.0f64;
    let mut reached = 0usize;

    for i in 0..n_trips {
        let (se, de) = match i % 3 {
            0 => (priv_edges[(next() as usize) % priv_edges.len()], pub_edges[(next() as usize) % pub_edges.len()]),
            1 => (pub_edges[(next() as usize) % pub_edges.len()], priv_edges[(next() as usize) % priv_edges.len()]),
            _ => (
                priv_edges[(next() as usize) % priv_edges.len()],
                priv_edges[(next() as usize) % priv_edges.len()],
            ),
        };
        let src = at(g, se, 0.25 + (next() as f64 / u32::MAX as f64) * 0.5);
        let dst = at(g, de, 0.25 + (next() as f64 / u32::MAX as f64) * 0.5);

        let t0 = Instant::now();
        let want = s_astar.route(g, &m_base, &src, &dst);
        let dt_a = t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        let got = s_tt.route(g, &m_tt, &src, &dst);
        let dt_t = t1.elapsed().as_secs_f64();

        t_astar_all += dt_a;
        t_tt_all += dt_t;

        match s_tt.last_turn_table {
            Outcome::Used => {
                used += 1;
                t_astar_used += dt_a;
                t_tt_used += dt_t;
            }
            Outcome::Ineligible => ineligible += 1,
            Outcome::ViaBanFallback => via_fb += 1,
            Outcome::NoPublicRoute => no_pub_fb += 1,
            Outcome::UnpackFallback => unpack_fb += 1,
        }

        match (&want, &got) {
            (Some(w), Some(r)) => {
                reached += 1;
                let diff = (f64::from(r.weight) - f64::from(w.weight)).abs();
                let tol = (f64::from(w.weight.abs()) * 1e-4).max(1e-2);
                assert!(
                    diff <= tol,
                    "trip {i} mismatch (outcome={:?}): tt={} vs astar={} (diff={diff})",
                    s_tt.last_turn_table,
                    r.weight,
                    w.weight
                );
                let (rd, rs) = measure(&r.des, &src, &dst);
                let (wd, ws) = measure(&w.des, &src, &dst);
                // On exact weight ties, distance/duration may differ only if two
                // distinct equal-cost paths exist; otherwise assert strict parity.
                if r.des == w.des {
                    assert!((rd - wd).abs() <= 1e-3 && (rs - ws).abs() <= 1e-3);
                } else {
                    assert!(
                        (rd - wd).abs() <= (wd * 1e-3).max(1.0) || diff <= tol,
                        "trip {i} measure mismatch: tt=({rd}, {rs}) vs astar=({wd}, {ws})"
                    );
                }
            }
            (None, None) => {}
            _ => panic!(
                "trip {i} reachability mismatch (outcome={:?}): want={} got={}",
                s_tt.last_turn_table,
                want.is_some(),
                got.is_some()
            ),
        }
    }

    eprintln!(
        "Missouri {n_trips} private-end car trips ({reached} reached): Used={used} ({:.1}%), Ineligible={ineligible}, ViaBan={via_fb}, NoPublic={no_pub_fb}, Unpack={unpack_fb}",
        used as f64 * 100.0 / n_trips as f64
    );
    if used > 0 {
        eprintln!(
            "Used-only avg: A*={:.3} ms, TT={:.3} ms, speedup={:.1}x",
            t_astar_used * 1000.0 / used as f64,
            t_tt_used * 1000.0 / used as f64,
            t_astar_used / t_tt_used.max(1e-9)
        );
    }
    eprintln!(
        "All-300 avg:   A*={:.3} ms, TT={:.3} ms, speedup={:.1}x",
        t_astar_all * 1000.0 / n_trips as f64,
        t_tt_all * 1000.0 / n_trips as f64,
        t_astar_all / t_tt_all.max(1e-9)
    );
    let _ = std::fs::remove_file(&tt_path);
}

#[test]
#[ignore = "requires local .swmap graph via SIDEWINDER_BENCH_GRAPH"]
fn missouri_multifrontal_streaming_parity_and_determinism() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::customize::TopologyPrep;
    use sidewinder_core::hierarchy::turn_table::{self, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection};
    use sidewinder_core::hierarchy::{self};
    use sidewinder_core::search::SearchControl;
    use sidewinder_core::sections::resident;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH to .swmap path"));
    let hier_path = PathBuf::from(format!("{}.hier", graph_path.display()));
    let work_dir = match std::env::var("SIDEWINDER_BENCH_SCRATCH") {
        Ok(p) => PathBuf::from(p),
        Err(_) => scratch_dir("mo-mf-parity"),
    };
    std::fs::create_dir_all(&work_dir).unwrap();

    let g = Box::leak(Box::new(graph::load(&graph_path).expect("load missouri.swmap")));
    let h_loaded = hierarchy::load(&hier_path, g).expect("load missouri.swmap.hier");
    let hierarchy_id = h_loaded.id().to_string();
    let h = Arc::new(h_loaded.hierarchy);
    let down = Arc::new(h_loaded.down.expect("missouri.swmap.hier must have down"));
    let prep = TopologyPrep::new(&h);

    // Measure `down_*` residency BEFORE customization so we can verify Stage (b)
    // faults ZERO `.hier` `down_*` pages!
    let down_slices: [&[u8]; 3] = [
        bytemuck::cast_slice(&down.first),
        bytemuck::cast_slice(&down.head),
        bytemuck::cast_slice(&down.arc),
    ];
    let down_res_before = resident(&down_slices);

    let mut rng = 0xCAFE_BABE_1234_5678u64;
    let mut next_u64 = || {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        rng
    };

    for name in ["safer", "direct", "car"] {
        let params = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &params).unwrap();
        let tt_path = work_dir.join(format!("mo-{name}.tt"));
        let fixed_meta = serde_json::json!({"seconds": null});

        let report = turn_table::customize_to_file_with_prep(&tt_path, g, &h, &hierarchy_id, &prof, true, &prep, &fixed_meta, Some(&work_dir), &|| false)
            .unwrap()
            .unwrap();

        let down_res_after = resident(&down_slices);
        if name == "safer" {
            eprintln!(
                "Missouri .hier down_* residency: before={:.2}% after={:.2}% (must not grow during customization!)",
                down_res_before * 100.0,
                down_res_after * 100.0
            );
        }

        // Verify bit-determinism on Missouri `car` across 1 vs 4 threads!
        if name == "car" {
            let p1 = work_dir.join("mo-car-t1.tt");
            let p4 = work_dir.join("mo-car-t4.tt");
            let pool1 = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            let pool4 = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
            pool1
                .install(|| turn_table::customize_to_file_with_prep(&p1, g, &h, &hierarchy_id, &prof, true, &prep, &fixed_meta, Some(&work_dir), &|| false))
                .unwrap()
                .unwrap();
            pool4
                .install(|| turn_table::customize_to_file_with_prep(&p4, g, &h, &hierarchy_id, &prof, true, &prep, &fixed_meta, Some(&work_dir), &|| false))
                .unwrap()
                .unwrap();
            let b1 = std::fs::read(&p1).unwrap();
            let b4 = std::fs::read(&p4).unwrap();
            let b_main = std::fs::read(&tt_path).unwrap();
            assert_eq!(b1, b4, "Missouri car .tt must be byte-identical across 1 vs 4 threads");
            assert_eq!(b1, b_main, "Missouri car .tt must be byte-identical across 1 vs default threads");
            let _ = std::fs::remove_file(&p1);
            let _ = std::fs::remove_file(&p4);
            eprintln!("Missouri car byte-for-byte determinism across 1/4/all threads: PASS ({} bytes)", b1.len());
        }

        // Full O(N) `load_verified` on the streamed `.tt` file!
        let loaded = turn_table::load_verified(&tt_path, g, &hierarchy_id, Arc::clone(&h), Some(Arc::clone(&down)), Arc::new(OnceLock::new()))
            .expect("load_verified must pass on streamed Missouri .tt");

        let m_base = Metric::lazy(g, params.clone());
        let m_tt = m_base.clone().with_turn_table(Some(Arc::clone(&loaded.table)));
        let mut s_astar = Search::new(g);
        let mut s_tt = Search::new(g);

        // Collect usable public edges for this profile.
        let usable_edges: Vec<u32> = (0..g.n_edges() as u32)
            .filter(|&e| turn_table::public_weight(g, &m_base, e * 2).is_finite() || turn_table::public_weight(g, &m_base, e * 2 + 1).is_finite())
            .collect();

        let n_routes = 500usize;
        let mut used = 0usize;
        let mut reached = 0usize;
        let mut via_fb = 0usize;
        let mut unpack_fb = 0usize;
        let mut no_pub = 0usize;
        let mut inelig = 0usize;

        for i in 0..n_routes {
            let se = usable_edges[(next_u64() as usize) % usable_edges.len()];
            let de = usable_edges[(next_u64() as usize) % usable_edges.len()];
            let sf = 0.1 + ((next_u64() >> 32) as f64 / u32::MAX as f64) * 0.8;
            let df = 0.1 + ((next_u64() >> 32) as f64 / u32::MAX as f64) * 0.8;
            let src = at(g, se, sf);
            let dst = at(g, de, df);

            let want = s_astar.route(g, &m_base, &src, &dst);
            let got = s_tt.route(g, &m_tt, &src, &dst);
            match s_tt.last_turn_table {
                Outcome::Used => used += 1,
                Outcome::ViaBanFallback => via_fb += 1,
                Outcome::UnpackFallback => unpack_fb += 1,
                Outcome::NoPublicRoute => no_pub += 1,
                Outcome::Ineligible => inelig += 1,
            }
            assert_eq!(unpack_fb, 0, "Missouri {name} trip {i} triggered UnpackFallback!");
            match (&want, &got) {
                (Some(w), Some(r)) => {
                    reached += 1;
                    let diff = (f64::from(r.weight) - f64::from(w.weight)).abs();
                    let tol = (f64::from(w.weight.abs()) * 1e-4).max(1e-2);
                    assert!(
                        diff <= tol,
                        "Missouri {name} trip {i} weight mismatch: tt={} vs astar={} (diff={diff})",
                        r.weight,
                        w.weight
                    );
                }
                (None, None) => {}
                _ => panic!("Missouri {name} trip {i} reachability mismatch: want={} got={}", want.is_some(), got.is_some()),
            }
        }

        // Also verify SharedForwardQuery + TurnTableRphastQuery matrix parity (10 x 20 = 200 cells).
        let sources: Vec<_> = (0..10)
            .map(|_| {
                let e = usable_edges[(next_u64() as usize) % usable_edges.len()];
                at(g, e, 0.5)
            })
            .collect();
        let targets: Vec<_> = (0..20)
            .map(|_| {
                let e = usable_edges[(next_u64() as usize) % usable_edges.len()];
                at(g, e, 0.5)
            })
            .collect();
        let ctrl = SearchControl::unlimited();
        let sel = TurnTableTargetSelection::new(&loaded.table, g, &m_tt, &targets, &ctrl).unwrap();
        let mut rphast = TurnTableRphastQuery::default();
        let mut shared = SharedForwardQuery::default();
        let mut cells = vec![turn_table::MatrixCell::Unreachable; targets.len()];
        let mut shared_cells = vec![turn_table::MatrixCell::Unreachable; targets.len()];
        let mut rphast_ok = 0usize;
        for (si, src) in sources.iter().enumerate() {
            rphast.one_to_many(&loaded.table, g, &m_tt, &sel, src, &ctrl, &mut cells).unwrap();
            shared.one_to_many(&loaded.table, g, &m_tt, src, &targets, &ctrl, &mut shared_cells).unwrap();
            for (ti, dst) in targets.iter().enumerate() {
                let c_r = cells[ti];
                let c_s = shared_cells[ti];
                assert!(
                    !matches!(c_r, turn_table::MatrixCell::Fallback(Outcome::UnpackFallback)),
                    "{name} rphast triggered UnpackFallback at ({si},{ti})"
                );
                assert!(
                    !matches!(c_s, turn_table::MatrixCell::Fallback(Outcome::UnpackFallback)),
                    "{name} shared triggered UnpackFallback at ({si},{ti})"
                );
                match (c_r, c_s) {
                    (turn_table::MatrixCell::Reached { cost: a, .. }, turn_table::MatrixCell::Reached { cost: b, .. }) => {
                        let diff = (f64::from(a) - f64::from(b)).abs();
                        assert!(diff <= (f64::from(a.abs()) * 1e-4).max(1e-2), "{name} rphast vs shared mismatch ({si},{ti})");
                        if si == 0 {
                            let want = s_astar.route(g, &m_base, src, dst).expect("A* route for matrix cell");
                            let d_a = (f64::from(a) - f64::from(want.weight)).abs();
                            assert!(
                                d_a <= (f64::from(want.weight.abs()) * 1e-4).max(1e-2),
                                "{name} rphast vs A* mismatch ({si},{ti})"
                            );
                        }
                        rphast_ok += 1;
                    }
                    (turn_table::MatrixCell::Unreachable, turn_table::MatrixCell::Unreachable)
                    | (turn_table::MatrixCell::Fallback(_), turn_table::MatrixCell::Fallback(_)) => {
                        rphast_ok += 1;
                    }
                    _ => panic!("{name} rphast vs shared cell mismatch ({si},{ti}): {c_r:?} vs {c_s:?}"),
                }
            }
        }

        eprintln!(
            "Missouri {name}: file={:.1} MB, spill={:.1} MB, {n_routes} routes ({reached} reached): Used={used}, ViaBan={via_fb}, NoPublic={no_pub}, Inelig={inelig}, UnpackFallback={unpack_fb}, RPHAST/Shared={rphast_ok}/200 OK",
            report.file_bytes as f64 / 1e6,
            report.peak_spill_bytes as f64 / 1e6,
        );
        drop(m_tt);
        drop(loaded);
        let _ = std::fs::remove_file(&tt_path);
    }

    // Confirm zero leaked spill dirs/files in work_dir.
    let leaked: Vec<_> = std::fs::read_dir(&work_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".sw-tt-spill-") || n.contains(".partial."))
        .collect();
    assert!(leaked.is_empty(), "leaked temp files in work_dir: {leaked:?}");
    let _ = std::fs::remove_dir_all(&work_dir);
}

#[cfg(unix)]
fn evict_slice(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let start = bytes.as_ptr() as usize & !(page - 1);
        let len = bytes.as_ptr() as usize + bytes.len() - start;
        #[cfg(target_os = "macos")]
        let _ = libc::msync(start as *mut libc::c_void, len, libc::MS_INVALIDATE);
        let _ = libc::madvise(start as *mut libc::c_void, len, libc::MADV_DONTNEED);
    }
}

#[cfg(unix)]
fn evict_tt_hier(tt: &sidewinder_core::hierarchy::TurnTable) {
    if let Some(m) = tt.mapping() {
        evict_slice(&m[..]);
    }
    if let Some(m) = tt.topology.up_head.mapping() {
        evict_slice(&m[..]);
    }
}

fn build_pool_with_tt_v2(g: &Graph, dir: &std::path::Path, profiles: &[&str], perfect_prune: bool, hot_min: u32, no_down: bool) -> Arc<Pool> {
    let j = Junctions::of(g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &order).unwrap();
    let hier_path = dir.join("test.swmap.hier");
    let meta = serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(g) });
    if no_down {
        h.write_serving(&hier_path, &meta).unwrap();
    } else {
        h.write(&hier_path, &meta).unwrap();
    }
    let id = h.id();
    let opts = turn_table::StreamOptions {
        perfect_prune,
        format: turn_table::TtFormat::V2 { hot_min },
        ..turn_table::StreamOptions::default()
    };

    for &name in profiles {
        let p = Params::builtin(name, None).unwrap();
        if let Some(tp) = turn_table::Profile::of(g, name, &p) {
            turn_table::customize_to_file_with_options(&turn_table::path_for(&hier_path, &tp), g, &h, &id, &tp, &opts, &serde_json::json!({}), &|| {
                false
            })
            .unwrap()
            .unwrap();
        }
    }
    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused files: {:?}", pool.refused);
    assert!(pool.order.get().is_none(), "pure-V2 pool must leave Pool::order unallocated");
    assert_eq!(pool.has_down(), !no_down);
    Arc::new(pool)
}

#[test]
fn cold_prefetch_parity_query_shared_and_rphast_on_mmap() {
    use sidewinder_core::hierarchy::turn_table::{
        MatrixCell, Query, QueryResult, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, prefetch,
    };
    use sidewinder_core::search::SearchControl;

    struct RestorePrefetch;
    impl Drop for RestorePrefetch {
        fn drop(&mut self) {
            prefetch::set_enabled(true);
        }
    }
    let _guard = RestorePrefetch;

    let g = adversarial_graph(707, 10);
    let dir = scratch_dir("prefetch-parity");
    let profiles = ["direct", "safer", "car"];
    let pool = build_pool_with_tt(&g, &dir, &profiles, true);
    let ctrl = SearchControl::unlimited();
    let ne = g.n_edges() as u32;
    let mut rng = Rng(0x7070_CAFE_1234);

    let pairs: Vec<_> = (0..60)
        .map(|i| {
            let (ea, eb) = if i < 6 {
                let e = rng.next(ne);
                (e, e)
            } else {
                (rng.next(ne), rng.next(ne))
            };
            (at(&g, ea, rng.frac()), at(&g, eb, rng.frac()))
        })
        .collect();
    let sources: Vec<_> = (0..8).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    let targets: Vec<_> = (0..12).map(|_| at(&g, rng.next(ne), rng.frac())).collect();

    let assert_cell_eq = |ctx: &str, a: MatrixCell, b: MatrixCell| match (a, b) {
        (
            MatrixCell::Reached {
                cost: ca,
                distance: da,
                duration: ta,
            },
            MatrixCell::Reached {
                cost: cb,
                distance: db,
                duration: tb,
            },
        ) => {
            assert_eq!(ca.to_bits(), cb.to_bits(), "{ctx}: cost bits differ");
            assert_eq!(da.to_bits(), db.to_bits(), "{ctx}: distance bits differ");
            assert_eq!(ta.to_bits(), tb.to_bits(), "{ctx}: duration bits differ");
        }
        (MatrixCell::Unreachable, MatrixCell::Unreachable) => {}
        (MatrixCell::Fallback(ra), MatrixCell::Fallback(rb)) => assert_eq!(ra, rb, "{ctx}: fallback differs"),
        _ => panic!("{ctx}: matrix cell variant mismatch: {a:?} vs {b:?}"),
    };

    // Force coldness on this thread so EVERY climb, unpack, SharedForwardQuery,
    // TurnTableTargetSelection, and TurnTableRphastQuery prefetch path executes
    // deterministically (including on Linux CI where MADV_DONTNEED does not evict
    // clean file-backed page cache pages).
    let _force_cold = prefetch::force_cold_guard();

    for &name in &profiles {
        let p = Params::builtin(name, None).unwrap();
        let tt = pool.turn_table_for(&g, &p).expect("mapped .tt loaded");
        assert!(tt.mapping().is_some(), "expected mmap-backed .tt file");
        assert!(tt.topology.up_head.mapping().is_some(), "expected mmap-backed .hier file");
        let m = Metric::lazy(&g, p).with_turn_table(Some(tt.clone()));

        let mut q_off = Query::default();
        let mut q_on = Query::default();
        let before_query = prefetch::stats();
        for (i, (sa, sb)) in pairs.iter().enumerate() {
            prefetch::set_enabled(false);
            let r_off = q_off.route(&tt, &g, &m, sa, sb, &ctrl);
            #[cfg(unix)]
            if i % 10 == 0 {
                evict_tt_hier(&tt);
            }
            prefetch::set_enabled(true);
            let r_on = q_on.route(&tt, &g, &m, sa, sb, &ctrl);
            match (r_off, r_on) {
                (QueryResult::Found(a), QueryResult::Found(b)) => {
                    assert_eq!(a.weight.to_bits(), b.weight.to_bits(), "{name} pair {i} weight");
                    assert_eq!(a.des, b.des, "{name} pair {i} des");
                    assert_eq!(a.same_edge, b.same_edge, "{name} pair {i} same_edge");
                    assert_eq!(a.settled, b.settled, "{name} pair {i} settled");
                }
                (QueryResult::NoRoute { settled: a }, QueryResult::NoRoute { settled: b }) => {
                    assert_eq!(a, b, "{name} pair {i} NoRoute settled");
                }
                (QueryResult::Fallback { reason: ra, settled: sa_cnt }, QueryResult::Fallback { reason: rb, settled: sb_cnt }) => {
                    assert_eq!((ra, sa_cnt), (rb, sb_cnt), "{name} pair {i} Fallback");
                }
                (QueryResult::Stopped { reason: ra, settled: sa_cnt }, QueryResult::Stopped { reason: rb, settled: sb_cnt }) => {
                    assert_eq!((ra, sa_cnt), (rb, sb_cnt), "{name} pair {i} Stopped");
                }
                (a, b) => panic!(
                    "{name} pair {i} variant mismatch: {:?} vs {:?}",
                    std::mem::discriminant(&a),
                    std::mem::discriminant(&b)
                ),
            }
        }
        let after_query = prefetch::stats();
        #[cfg(unix)]
        {
            assert!(
                after_query.waves > before_query.waves && after_query.bytes > before_query.bytes,
                "{name}: forced-cold Query::route must emit prefetch waves and bytes: {before_query:?} -> {after_query:?}"
            );
        }

        // SharedForwardQuery one_to_many & many_to_one parity + real cold stats.
        let mut shared_off = SharedForwardQuery::default();
        let mut shared_on = SharedForwardQuery::default();
        let mut cells_off = vec![MatrixCell::Unreachable; targets.len()];
        let mut cells_on = vec![MatrixCell::Unreachable; targets.len()];
        let before_shared = prefetch::stats();
        for (si, src) in sources.iter().enumerate() {
            prefetch::set_enabled(false);
            shared_off.one_to_many(&tt, &g, &m, src, &targets, &ctrl, &mut cells_off).unwrap();
            prefetch::set_enabled(true);
            shared_on.one_to_many(&tt, &g, &m, src, &targets, &ctrl, &mut cells_on).unwrap();
            for ti in 0..targets.len() {
                assert_cell_eq(&format!("{name} shared 1xN ({si},{ti})"), cells_off[ti], cells_on[ti]);
            }
        }
        let mut m2o_off = vec![MatrixCell::Unreachable; sources.len()];
        let mut m2o_on = vec![MatrixCell::Unreachable; sources.len()];
        for (ti, dst) in targets.iter().enumerate() {
            prefetch::set_enabled(false);
            shared_off.many_to_one(&tt, &g, &m, &sources, dst, &ctrl, &mut m2o_off).unwrap();
            prefetch::set_enabled(true);
            shared_on.many_to_one(&tt, &g, &m, &sources, dst, &ctrl, &mut m2o_on).unwrap();
            for si in 0..sources.len() {
                assert_cell_eq(&format!("{name} shared Nx1 ({si},{ti})"), m2o_off[si], m2o_on[si]);
            }
        }
        let after_shared = prefetch::stats();
        #[cfg(unix)]
        {
            assert!(
                after_shared.waves > before_shared.waves && after_shared.bytes > before_shared.bytes,
                "{name}: forced-cold SharedForwardQuery must emit prefetch waves and bytes: {before_shared:?} -> {after_shared:?}"
            );
        }

        // TurnTableTargetSelection + TurnTableRphastQuery parity + real cold stats.
        let before_sel = prefetch::stats();
        prefetch::set_enabled(false);
        let sel_off = TurnTableTargetSelection::new(&tt, &g, &m, &targets, &ctrl).unwrap();
        prefetch::set_enabled(true);
        let sel_on = TurnTableTargetSelection::new(&tt, &g, &m, &targets, &ctrl).unwrap();
        let after_sel = prefetch::stats();
        #[cfg(unix)]
        {
            assert!(
                after_sel.waves > before_sel.waves && after_sel.bytes > before_sel.bytes,
                "{name}: forced-cold TurnTableTargetSelection must emit prefetch waves and bytes: {before_sel:?} -> {after_sel:?}"
            );
        }

        let mut rp_off = TurnTableRphastQuery::default();
        let mut rp_on = TurnTableRphastQuery::default();
        let mut costs_off = vec![0.0f32; targets.len()];
        let mut costs_on = vec![0.0f32; targets.len()];
        let before_rp = prefetch::stats();
        for (si, src) in sources.iter().enumerate() {
            prefetch::set_enabled(false);
            rp_off.one_to_many(&tt, &g, &m, &sel_off, src, &ctrl, &mut cells_off).unwrap();
            rp_off.one_to_many_costs(&tt, &g, &m, &sel_off, src, &mut costs_off);
            prefetch::set_enabled(true);
            rp_on.one_to_many(&tt, &g, &m, &sel_on, src, &ctrl, &mut cells_on).unwrap();
            rp_on.one_to_many_costs(&tt, &g, &m, &sel_on, src, &mut costs_on);
            for ti in 0..targets.len() {
                assert_cell_eq(&format!("{name} rphast 1xN ({si},{ti})"), cells_off[ti], cells_on[ti]);
                assert_eq!(costs_off[ti].to_bits(), costs_on[ti].to_bits(), "{name} rphast cost ({si},{ti})");
            }
        }
        let after_rp = prefetch::stats();
        #[cfg(unix)]
        {
            assert!(
                after_rp.waves > before_rp.waves && after_rp.bytes > before_rp.bytes,
                "{name}: forced-cold TurnTableRphastQuery must emit prefetch waves and bytes: {before_rp:?} -> {after_rp:?}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires local .swmap graph via SIDEWINDER_BENCH_GRAPH"]
fn swttch02_build_and_load_verified_bench() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy;
    use sidewinder_core::hierarchy::customize::TopologyPrep;
    use sidewinder_core::hierarchy::turn_table::{self, TtFormat};
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH to .swmap path"));
    let hier_path = PathBuf::from(format!("{}.hier", graph_path.display()));
    let work_dir = match std::env::var("SIDEWINDER_BENCH_SCRATCH") {
        Ok(p) => PathBuf::from(p),
        Err(_) => scratch_dir("swttch02-bench"),
    };
    std::fs::create_dir_all(&work_dir).unwrap();

    let g = Box::leak(Box::new(graph::load(&graph_path).expect("load .swmap")));
    let h_loaded = hierarchy::load(&hier_path, g).expect("load .swmap.hier");
    let hierarchy_id = h_loaded.id().to_string();
    let h = Arc::new(h_loaded.hierarchy);
    let prep = TopologyPrep::new(&h);

    for name in ["direct", "safer", "car"] {
        let params = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &params).unwrap();
        let tt_path = work_dir.join(format!("v2-{name}.tt"));
        let rep = turn_table::customize::customize_to_file_with_prep_format(
            &tt_path,
            g,
            &h,
            &hierarchy_id,
            &prof,
            true,
            TtFormat::V2 {
                hot_min: turn_table::DEFAULT_HOT_MIN,
            },
            &prep,
            &serde_json::json!({}),
            Some(&work_dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let t_ver = std::time::Instant::now();
        let ord_lock = Arc::new(OnceLock::new());
        let loaded = turn_table::load_verified(&tt_path, g, &hierarchy_id, Arc::clone(&h), None, Arc::clone(&ord_lock)).unwrap();
        let ver_s = t_ver.elapsed().as_secs_f64();
        assert_eq!(loaded.table.format_version(), 2);
        assert!(ord_lock.get().is_none(), "V2 load_verified must not populate order");
        let pin = loaded.table.hot_pin_ranges().expect("V2 must provide hot_pin_ranges");
        assert_eq!(pin.records.len(), rep.hot_bytes as usize);
        if !pin.records.is_empty() {
            assert_eq!(pin.records.as_ptr() as usize & 4095, 0);
        }
        assert!(!loaded.table.is_mapping_shared());
        let extra = Arc::clone(loaded.table.mapping().unwrap());
        assert!(loaded.table.is_mapping_shared());
        drop(extra);
        assert!(!loaded.table.is_mapping_shared());
        eprintln!(
            "SWTTCH02 {name}: file={:.2} MB, hot={} ({:.2} MB), build={:.2}s, load_verified={ver_s:.2}s (OK)",
            rep.file_bytes as f64 / 1e6,
            rep.hot_count,
            rep.hot_bytes as f64 / 1e6,
            rep.seconds.iter().sum::<f64>(),
        );
        let _ = std::fs::remove_file(&tt_path);
    }
}

/// Full `SWTTCH02` differential parity across all modes, both pruning regimes,
/// all-hot / mixed hot+cold / all-cold thresholds, on `--no-down` hierarchies
/// with `Pool::order` remaining strictly unallocated.
#[test]
fn swttch02_randomized_parity_all_modes_hot_cold_and_no_down() {
    let profiles = ["direct", "safer", "explore", "walk-direct", "car"];
    let mut total_checked = 0usize;
    let mut total_found = 0usize;

    for &(hot_min, perfect_prune, seed) in &[(1u32, true, 101u64), (6u32, true, 202u64), (6u32, false, 303u64), (1_000_000u32, true, 404u64)] {
        let g = adversarial_graph(seed, 8);
        let dir_v1 = scratch_dir(&format!("v2-rand-v1-{seed}-{hot_min}"));
        let dir_v2 = scratch_dir(&format!("v2-rand-v2-{seed}-{hot_min}"));
        let pool_v1 = build_pool_with_tt(&g, &dir_v1, &profiles, perfect_prune);
        let pool_v2 = build_pool_with_tt_v2(&g, &dir_v2, &profiles, perfect_prune, hot_min, true);
        let mut rng = Rng(seed * 997 + 17);
        let ne = g.n_edges() as u32;

        for &name in &profiles {
            let p = unsided(Params::builtin(name, None).unwrap());
            let m_base = Metric::lazy(&g, p.clone());
            let tt_v1 = pool_v1.turn_table_for(&g, &p).expect("V1 table");
            let tt_v2 = pool_v2.turn_table_for(&g, &p).expect("V2 table");
            assert_eq!(tt_v2.format_version(), 2);
            assert!(tt_v2.down.is_none());
            let m_v1 = m_base.clone().with_turn_table(Some(tt_v1));
            let m_v2 = m_base.clone().with_turn_table(Some(tt_v2));
            let mut s_astar = Search::new(&g);
            let mut s_v1 = Search::new(&g);
            let mut s_v2 = Search::new(&g);

            for i in 0..80 {
                let (ea, eb) = if i < 8 {
                    let e = rng.next(ne);
                    (e, e)
                } else {
                    (rng.next(ne), rng.next(ne))
                };
                let (fa, fb) = if i < 3 { (0.5, 0.5) } else { (rng.frac(), rng.frac()) };
                let sa = at(&g, ea, fa);
                let sb = at(&g, eb, fb);

                let want = s_astar.route(&g, &m_base, &sa, &sb);
                let got_v1 = s_v1.route(&g, &m_v1, &sa, &sb);
                let got_v2 = s_v2.route(&g, &m_v2, &sa, &sb);
                assert_eq!(s_v2.last_turn_table, Outcome::Used, "hot_min={hot_min} profile={name} i={i}");
                assert_eq!(s_v1.last_turn_table, Outcome::Used);

                match (want, got_v1, got_v2) {
                    (None, None, None) => {}
                    (Some(w), Some(r1), Some(r2)) => {
                        total_found += 1;
                        if !m_base.is_car() {
                            validate(&g, &m_base, &sa, &sb, &r2);
                        }
                        let ctx = format!("hot_min={hot_min} perfect={perfect_prune} seed={seed} profile={name} i={i}");
                        close(f64::from(r2.weight), f64::from(w.weight), &ctx);
                        close(f64::from(r2.weight), f64::from(r1.weight), &ctx);
                    }
                    (w, r1, r2) => panic!(
                        "reachability mismatch hot_min={hot_min} profile={name} i={i}: astar={} v1={} v2={}",
                        w.is_some(),
                        r1.is_some(),
                        r2.is_some()
                    ),
                }
                total_checked += 1;
            }
        }
        assert!(pool_v2.order.get().is_none(), "V2 queries must never allocate Pool::order");
        let _ = std::fs::remove_dir_all(&dir_v1);
        let _ = std::fs::remove_dir_all(&dir_v2);
    }
    assert!(total_checked >= 1600);
    assert!(total_found > 800);
}

/// Edge-case parity for `SWTTCH02` across both hot and cold records on `--no-down`:
/// - `WIDE_PORT` (`deg >= 16`) + `LONG_ARC` (`>= 255` entries on a single arc)
/// - P-turns, self-loops, sub-1e-6 strict loop override, 0-weight loop cycles
/// - Multi-edge via-way bans (`passes_via_bans` -> `ViaBanFallback`)
/// - Deep 3,200-level elimination tree on a 512 KiB stack
#[test]
fn swttch02_wide_port_long_arc_loops_pturns_zero_cycle_viaban_and_deep_tree() {
    // 1. Two 34-degree hubs `u` and `v` joined through a contracted witness `z` with
    //    17 parallel `u-z` and 17 parallel `z-v` lanes and turn bans pairing each outer
    //    feeder `i` exclusively with lane `i` -> ALL `17 x 17 = 289 >= 255` entries survive
    //    `perfect_prune = true` on the single arc `(u, v)`, exercising BOTH `WIDE_PORT`
    //    (`deg = 34`) AND the 4-byte `LONG_ARC` (`>= 255`) extension in BOTH hot & cold V2!
    {
        const K: usize = 17;
        let (u, z, v) = (0u32, 1u32, 2u32);
        let mut nodes = vec![[-10_000, 0], [0, 0], [10_000, 0]];
        for i in 0..K {
            nodes.push([-20_000, (i as i32 - 8) * 1_000]);
        }
        for j in 0..K {
            nodes.push([20_000, (j as i32 - 8) * 1_000]);
        }
        let mut net = Network::new(&nodes);
        let set_unit = |s: &mut sidewinder_core::test_support::Street| {
            s.way.bike_speed_fwd = 3.6;
            s.way.bike_speed_bwd = 3.6;
            s.way.bike_priority = 1.0;
        };
        for i in 0..K {
            let s = net.edge(u, z);
            set_unit(s);
            s.shape = vec![nodes[u as usize], [-5_000, (i as i32 - 8) * 200], nodes[z as usize]];
        }
        for j in 0..K {
            let s = net.edge(z, v);
            set_unit(s);
            s.shape = vec![nodes[z as usize], [5_000, (j as i32 - 8) * 200], nodes[v as usize]];
        }
        for i in 0..K {
            set_unit(net.edge(3 + i as u32, u));
        }
        for j in 0..K {
            set_unit(net.edge(v, 3 + (K + j) as u32));
        }
        let mut g = net.build();
        let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
        for i in 0..K {
            lens[i] = 100.0 + i as f32 * 3.0;
            lens[K + i] = 100.0 + i as f32 * 5.0;
        }
        g.set_v4_edge_len(keep(lens));
        let mut flags = g.node_flags.to_vec();
        flags[u as usize] |= u32::from(N_TURN_BAN);
        flags[v as usize] |= u32::from(N_TURN_BAN);
        g.node_flags = keep(flags);
        let mut bans: Vec<[u32; 2]> = Vec::new();
        let u_outs = g.out_arcs(u).to_vec();
        for i in 0..K {
            let fi_in = 2 * (2 * K + i) as u32;
            let fi_out = fi_in ^ 1;
            let sp_out = 2 * i as u32;
            let sp_in = sp_out ^ 1;
            for &out_de in &u_outs {
                if out_de != sp_out {
                    bans.push([fi_in, out_de]);
                }
                if out_de != fi_out {
                    bans.push([sp_in, out_de]);
                }
            }
        }
        let v_outs = g.out_arcs(v).to_vec();
        for j in 0..K {
            let sp_in = 2 * (K + j) as u32;
            let sp_out = sp_in ^ 1;
            let ej_out = 2 * (3 * K + j) as u32;
            let ej_in = ej_out ^ 1;
            for &out_de in &v_outs {
                if out_de != ej_out {
                    bans.push([sp_in, out_de]);
                }
                if out_de != sp_out {
                    bans.push([ej_in, out_de]);
                }
            }
        }
        bans.sort_unstable();
        bans.dedup();
        g.turn_bans = keep(bans);
        g.graph_id = graph::compute_graph_id(&g);

        let j = Junctions::of(&g);
        let mut ord: Vec<u32> = (3..nodes.len() as u32).collect();
        ord.push(z);
        ord.push(u);
        ord.push(v);
        let h = junction_hierarchy(&j, &ord).unwrap();
        let id = h.id();
        let mut p = Params::builtin("direct", None).unwrap();
        p.distance_influence = 0.0;
        let tp = turn_table::Profile::of(&g, "direct", &p).unwrap();

        for hot_min in [1u32, 100_000u32] {
            let dir = scratch_dir(&format!("v2-wide-long-{hot_min}"));
            let hier_path = dir.join("test.swmap.hier");
            h.write_serving(&hier_path, &serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(&g) }))
                .unwrap();
            let opts = turn_table::StreamOptions {
                perfect_prune: true,
                format: turn_table::TtFormat::V2 { hot_min },
                ..turn_table::StreamOptions::default()
            };
            let rep =
                turn_table::customize_to_file_with_options(&turn_table::path_for(&hier_path, &tp), &g, &h, &id, &tp, &opts, &serde_json::json!({}), &|| {
                    false
                })
                .unwrap()
                .unwrap();
            assert!(rep.counts.wide_ports >= 64, "hot_min={hot_min}: expected WIDE_PORT escapes");
            assert!(rep.counts.long_arcs >= 2, "hot_min={hot_min}: expected LONG_ARC escapes");
            assert!(
                rep.counts.up_entries >= 289 && rep.counts.down_entries >= 289,
                "hot_min={hot_min}: expected >= 289 entries on long arc, got up={} down={}",
                rep.counts.up_entries,
                rep.counts.down_entries
            );

            let pool = Pool::load(&hier_path, &g).unwrap();
            assert!(pool.order.get().is_none());
            let tt = pool.turn_table_for(&g, &p).unwrap();
            assert!(tt.counts().wide_ports >= 64);
            assert!(tt.counts().long_arcs >= 2);

            let m_base = Metric::lazy(&g, p.clone());
            let m_tt = m_base.clone().with_turn_table(Some(tt));
            let mut s_astar = Search::new(&g);
            let mut s_tt = Search::new(&g);

            // Route between low, mid, and high (>= 16!) feeder/exit spokes in BOTH directions!
            for &(fi, ej) in &[(0usize, 0usize), (0, 16), (16, 0), (16, 16), (7, 15), (15, 3)] {
                let ea = (2 * K + fi) as u32;
                let eb = (3 * K + ej) as u32;
                for (sa, sb) in [(at(&g, ea, 0.5), at(&g, eb, 0.5)), (at(&g, eb, 0.5), at(&g, ea, 0.5))] {
                    let want = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
                    let got = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
                    assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min} ({fi}<->{ej})");
                    assert_eq!(got.des, want.des, "hot_min={hot_min} ({fi}<->{ej}) des");
                    close(f64::from(got.weight), f64::from(want.weight), "V2 wide/long arc");
                }
            }
            assert!(pool.order.get().is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 2. P-turn, self-loop, and 0-weight loop cycle in BOTH hot and cold V2 records!
    {
        let mut net = Network::new(&[
            [-900_010_000, 380_000_000], // 0: West
            [-900_000_000, 380_000_000], // 1: Center (No-Left-Turn W->N)
            [-900_000_000, 380_010_000], // 2: North
            [-899_990_000, 380_000_000], // 3: East
            [-899_990_000, 379_990_000], // 4: SE
            [-900_000_000, 379_990_000], // 5: South
            [-899_995_000, 380_000_000], // 6: 0-weight cycle auxiliary node
        ]);
        net.edge(0, 1); // e0: W-Center
        net.edge(1, 2); // e1: Center-N
        net.edge(1, 3); // e2: Center-E
        net.edge(3, 4); // e3: E-SE
        net.edge(4, 5); // e4: SE-S
        net.edge(5, 1); // e5: S-Center
        let p2 = net.nodes[2];
        let sl = net.edge(2, 2); // e6: self-loop at node 2
        sl.shape = vec![p2, [p2[0] + 400, p2[1]], [p2[0] + 400, p2[1] + 400], p2];
        // Two edges forming a 0-weight cycle 3 <-> 6 at node 3 (tests lexicographic `(cost, hops)` Dijkstra).
        net.edge(3, 6); // e7
        net.edge(6, 3); // e8
        let mut g = net.build();
        let mut lens: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
        lens[7] = 0.0;
        lens[8] = 0.0;
        g.set_v4_edge_len(keep(lens));
        let mut flags = g.node_flags.to_vec();
        flags[1] |= u32::from(N_TURN_BAN);
        g.node_flags = keep(flags);
        g.turn_bans = keep(vec![[0, 2]]);
        g.graph_id = graph::compute_graph_id(&g);

        for hot_min in [1u32, 100_000u32] {
            let dir = scratch_dir(&format!("v2-pturn-{hot_min}"));
            let pool = build_pool_with_tt_v2(&g, &dir, &["direct"], true, hot_min, true);
            let p = Params::builtin("direct", None).unwrap();
            let tt = pool.turn_table_for(&g, &p).unwrap();
            assert!(tt.counts().loop_nodes > 0, "hot_min={hot_min}: expected loop nodes");

            let m_base = Metric::lazy(&g, p.clone());
            let m_tt = m_base.clone().with_turn_table(Some(tt));
            let mut s_astar = Search::new(&g);
            let mut s_tt = Search::new(&g);

            // P-turn W -> N revisiting node 1 twice (uses 0-weight turnaround cycle at node 3!).
            let sa = at(&g, 0, 0.2);
            let sb = at(&g, 1, 0.8);
            let want = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
            let got = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min}: P-turn");
            assert!(got.des.len() >= 6);
            close(f64::from(got.weight), f64::from(want.weight), "V2 P-turn");

            // Self-loop target!
            let sc = at(&g, 6, 0.5);
            let want_sl = s_astar.route(&g, &m_base, &sa, &sc).unwrap();
            let got_sl = s_tt.route(&g, &m_tt, &sa, &sc).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min}: self-loop");
            close(f64::from(got_sl.weight), f64::from(want_sl.weight), "V2 self-loop");

            // Route touching 0-weight cycle edges terminates cleanly and matches A*!
            let sd = at(&g, 7, 0.5);
            let want_z = s_astar.route(&g, &m_base, &sa, &sd).unwrap();
            let got_z = s_tt.route(&g, &m_tt, &sa, &sd).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min}: 0-weight cycle");
            close(f64::from(got_z.weight), f64::from(want_z.weight), "V2 0-weight cycle");

            assert!(pool.order.get().is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 3. Multi-edge via-way ban triggers exact `ViaBanFallback` on V2, while reverse uses `Outcome::Used`.
    {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_970_000, 380_000_000],
            [-899_980_000, 380_010_000],
        ]);
        net.edge(0, 1);
        net.edge(1, 2);
        net.edge(2, 3);
        net.edge(1, 4);
        net.edge(4, 2);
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
        g.graph_id = graph::compute_graph_id(&g);

        for hot_min in [1u32, 100_000u32] {
            let dir = scratch_dir(&format!("v2-viaban-{hot_min}"));
            let pool = build_pool_with_tt_v2(&g, &dir, &["direct"], true, hot_min, true);
            let p = Params::builtin("direct", None).unwrap();
            let m_base = Metric::lazy(&g, p.clone());
            let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g, &p));
            let mut s_astar = Search::new(&g);
            let mut s_tt = Search::new(&g);

            let sa = at(&g, 0, 0.2);
            let sb = at(&g, 2, 0.8);
            let want = s_astar.route(&g, &m_base, &sa, &sb).unwrap();
            let got = s_tt.route(&g, &m_tt, &sa, &sb).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::ViaBanFallback, "hot_min={hot_min}");
            assert_eq!(got.des, want.des);
            close(f64::from(got.weight), f64::from(want.weight), "V2 via-ban detour");

            let want_rev = s_astar.route(&g, &m_base, &sb, &sa).unwrap();
            let got_rev = s_tt.route(&g, &m_tt, &sb, &sa).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min}");
            close(f64::from(got_rev.weight), f64::from(want_rev.weight), "V2 via-ban reverse");
            assert!(pool.order.get().is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 4. Deep elimination tree (3,200 levels) unpacks iteratively on a 512 KiB stack on V2 `--no-down`.
    {
        const N: usize = 3200;
        let nodes: Vec<[i32; 2]> = (0..N).map(|i| [-900_000_000 + i as i32 * 100, 380_000_000]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..N - 1 {
            net.edge(i as u32, (i + 1) as u32);
        }
        let g = Box::leak(Box::new(net.build()));
        let j = Junctions::of(g);
        let order: Vec<u32> = (0..N as u32).collect();
        let h = junction_hierarchy(&j, &order).unwrap();
        let id = h.id();
        let p = Params::builtin("direct", None).unwrap();
        let tp = turn_table::Profile::of(g, "direct", &p).unwrap();
        let dir = scratch_dir("v2-deep-stack");
        let hier_path = dir.join("deep.swmap.hier");
        h.write_serving(&hier_path, &serde_json::json!({ "graph": sidewinder_core::hierarchy::stamp_of(g) }))
            .unwrap();
        let opts = turn_table::StreamOptions {
            perfect_prune: true,
            format: turn_table::TtFormat::V2 { hot_min: 16 },
            ..turn_table::StreamOptions::default()
        };
        turn_table::customize_to_file_with_options(&turn_table::path_for(&hier_path, &tp), g, &h, &id, &tp, &opts, &serde_json::json!({}), &|| {
            false
        })
        .unwrap()
        .unwrap();
        let pool = Pool::load(&hier_path, g).unwrap();
        let tt = pool.turn_table_for(g, &p).unwrap();

        let handle = std::thread::Builder::new()
            .name("v2-small-stack-unpack".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let m_base = Metric::lazy(g, p);
                let m_tt = m_base.clone().with_turn_table(Some(tt));
                let sa = at(g, 0, 0.2);
                let sb = at(g, (N - 2) as u32, 0.8);
                let mut s_astar = Search::new(g);
                let mut s_tt = Search::new(g);
                let want = s_astar.route(g, &m_base, &sa, &sb).unwrap();
                let got = s_tt.route(g, &m_tt, &sa, &sb).unwrap();
                assert_eq!(s_tt.last_turn_table, Outcome::Used);
                assert_eq!(got.des.len(), N - 1);
                close(f64::from(got.weight), f64::from(want.weight), "V2 deep chain cost");
            })
            .unwrap();
        handle.join().expect("V2 deep iterative unpack must not overflow 512 KiB stack");
        assert!(pool.order.get().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Car private / `access=destination` enclaves on `SWTTCH02` (both hot and cold
/// records, `--no-down`, `Pool::order` unallocated) match V1 and A* identically.
#[test]
fn swttch02_car_enclaves_and_private_streets_parity() {
    let p_car = Params::builtin("car", None).unwrap();

    // Case A: Single-boundary driveway + single-public-edge bridge + 2-boundary dest street + 3-boundary slow plaza.
    let make_driveway_graph = || {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_970_000, 380_000_000],
            [-899_990_000, 380_002_000],
            [-899_990_000, 380_004_000],
            [-899_980_000, 380_002_000],
        ]);
        net.edge(0, 1); // e0 pub
        net.edge(1, 2); // e1 pub (bridge)
        net.edge(2, 3); // e2 pub
        net.edge(1, 4); // e3 area 1
        net.edge(4, 5); // e4 area 1
        net.edge(2, 6); // e5 area 2
        let mut g = net.build();
        g.car_ways = keep(vec![
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            },
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            },
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            },
            CarWay {
                fwd: 30,
                bwd: 30,
                flags: CAR_ENDS_ONLY,
                _pad: 0,
            },
            CarWay {
                fwd: 30,
                bwd: 30,
                flags: CAR_ENDS_ONLY,
                _pad: 0,
            },
            CarWay {
                fwd: 30,
                bwd: 30,
                flags: CAR_ENDS_ONLY,
                _pad: 0,
            },
        ]);
        g.car_ends = keep(vec![[3, 1], [4, 1], [5, 2]]);
        g.graph_id = graph::compute_graph_id(&g);
        g
    };

    let g_drive = make_driveway_graph();
    for hot_min in [1u32, 100_000u32] {
        let dir = scratch_dir(&format!("v2-enclave-drive-{hot_min}"));
        let pool = build_pool_with_tt_v2(&g_drive, &dir, &["car"], true, hot_min, true);
        let m_base = Metric::lazy(&g_drive, p_car.clone());
        let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g_drive, &p_car));
        let mut s_astar = Search::new(&g_drive);
        let mut s_tt = Search::new(&g_drive);

        for (label, s, d) in [
            ("priv -> pub", at(&g_drive, 4, 0.7), at(&g_drive, 2, 0.6)),
            ("pub -> priv", at(&g_drive, 0, 0.4), at(&g_drive, 4, 0.7)),
            ("same enclave", at(&g_drive, 3, 0.5), at(&g_drive, 4, 0.7)),
            ("same priv edge", at(&g_drive, 4, 0.2), at(&g_drive, 4, 0.7)),
            ("bridge priv -> priv", at(&g_drive, 4, 0.5), at(&g_drive, 5, 0.5)),
            ("pub -> pub avoids priv", at(&g_drive, 0, 0.4), at(&g_drive, 2, 0.6)),
        ] {
            let want = s_astar.route(&g_drive, &m_base, &s, &d).unwrap();
            let got = s_tt.route(&g_drive, &m_tt, &s, &d).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min} {label}");
            assert_eq!(got.des, want.des, "hot_min={hot_min} {label}");
            close(f64::from(got.weight), f64::from(want.weight), label);
        }
        assert!(pool.order.get().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Case B: 3-boundary slow plaza dominated by public (`Outcome::Used`) vs 3-boundary C-shaped
    // compound (`Outcome::Ineligible`), testing `enclave::closed_turn_at` on both hot & cold V2!
    let mut pnet = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_960_000, 380_000_000],
        [-899_980_000, 380_002_000],
    ]);
    pnet.edge(0, 1);
    pnet.edge(1, 2);
    pnet.edge(2, 3);
    pnet.edge(3, 4);
    pnet.edge(1, 5);
    pnet.edge(2, 5);
    pnet.edge(3, 5);
    let mut g_plaza = pnet.build();
    g_plaza.car_ways = keep(vec![
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
        CarWay {
            fwd: 10,
            bwd: 10,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        },
    ]);
    g_plaza.car_ends = keep(vec![[4, 1], [5, 1], [6, 1]]);
    g_plaza.graph_id = graph::compute_graph_id(&g_plaza);

    for hot_min in [1u32, 100_000u32] {
        let dir = scratch_dir(&format!("v2-enclave-plaza-{hot_min}"));
        let pool = build_pool_with_tt_v2(&g_plaza, &dir, &["car"], true, hot_min, true);
        let m_base = Metric::lazy(&g_plaza, p_car.clone());
        let m_tt = m_base.clone().with_turn_table(pool.turn_table_for(&g_plaza, &p_car));
        let mut s_astar = Search::new(&g_plaza);
        let mut s_tt = Search::new(&g_plaza);

        for (label, s, d) in [
            ("pub -> plaza", at(&g_plaza, 0, 0.2), at(&g_plaza, 5, 0.5)),
            ("plaza -> pub", at(&g_plaza, 5, 0.5), at(&g_plaza, 3, 0.8)),
        ] {
            let want = s_astar.route(&g_plaza, &m_base, &s, &d).unwrap();
            let got = s_tt.route(&g_plaza, &m_tt, &s, &d).unwrap();
            assert_eq!(s_tt.last_turn_table, Outcome::Used, "hot_min={hot_min} {label}");
            assert_eq!(got.des, want.des);
            close(f64::from(got.weight), f64::from(want.weight), label);
        }
        assert!(pool.order.get().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Forced-cold `SWTTCH02` prefetch parity across `Query::route`, `SharedForwardQuery`
/// (`one_to_many`, `many_to_one`, bounded variants, `UnpackCache`), `TurnTableTargetSelection`,
/// and `TurnTableRphastQuery` (`one_to_many`, `one_to_many_costs`, `many_to_many`), on a
/// `--no-down` serving `.hier` with `Pool::order` strictly unallocated.
#[test]
fn swttch02_cold_prefetch_parity_query_shared_rphast_and_no_down() {
    use sidewinder_core::hierarchy::turn_table::{
        MatrixCell, Query, QueryResult, SharedForwardQuery, TurnTableRphastQuery, TurnTableTargetSelection, prefetch,
    };
    use sidewinder_core::search::SearchControl;

    struct RestorePrefetch;
    impl Drop for RestorePrefetch {
        fn drop(&mut self) {
            prefetch::set_enabled(true);
        }
    }
    let _guard = RestorePrefetch;

    let g = adversarial_graph(707, 10);
    let dir_v1 = scratch_dir("v2-pf-v1");
    let dir_v2 = scratch_dir("v2-pf-v2");
    let profiles = ["direct", "safer", "car"];
    let pool_v1 = build_pool_with_tt(&g, &dir_v1, &profiles, true);
    let pool_v2 = build_pool_with_tt_v2(&g, &dir_v2, &profiles, true, 6, true);
    let ctrl = SearchControl::unlimited();
    let ne = g.n_edges() as u32;
    let mut rng = Rng(0x7070_CAFE_5678);

    let pairs: Vec<_> = (0..60)
        .map(|i| {
            let (ea, eb) = if i < 6 {
                let e = rng.next(ne);
                (e, e)
            } else {
                (rng.next(ne), rng.next(ne))
            };
            (at(&g, ea, rng.frac()), at(&g, eb, rng.frac()))
        })
        .collect();
    let sources: Vec<_> = (0..8).map(|_| at(&g, rng.next(ne), rng.frac())).collect();
    let targets: Vec<_> = (0..12).map(|_| at(&g, rng.next(ne), rng.frac())).collect();

    let assert_cell_bits = |ctx: &str, a: MatrixCell, b: MatrixCell| match (a, b) {
        (
            MatrixCell::Reached {
                cost: ca,
                distance: da,
                duration: ta,
            },
            MatrixCell::Reached {
                cost: cb,
                distance: db,
                duration: tb,
            },
        ) => {
            assert_eq!(ca.to_bits(), cb.to_bits(), "{ctx}: cost bits differ");
            assert_eq!(da.to_bits(), db.to_bits(), "{ctx}: distance bits differ");
            assert_eq!(ta.to_bits(), tb.to_bits(), "{ctx}: duration bits differ");
        }
        (MatrixCell::Unreachable, MatrixCell::Unreachable) => {}
        (MatrixCell::Fallback(ra), MatrixCell::Fallback(rb)) => assert_eq!(ra, rb, "{ctx}: fallback differs"),
        _ => panic!("{ctx}: matrix cell variant mismatch: {a:?} vs {b:?}"),
    };
    let assert_cell_close = |ctx: &str, a: MatrixCell, b: MatrixCell| match (a, b) {
        (
            MatrixCell::Reached {
                cost: ca,
                distance: da,
                duration: ta,
            },
            MatrixCell::Reached {
                cost: cb,
                distance: db,
                duration: tb,
            },
        ) => {
            close(f64::from(ca), f64::from(cb), ctx);
            close(da, db, ctx);
            close(ta, tb, ctx);
        }
        (MatrixCell::Unreachable, MatrixCell::Unreachable) => {}
        (MatrixCell::Fallback(ra), MatrixCell::Fallback(rb)) => assert_eq!(ra, rb, "{ctx}: fallback differs"),
        _ => panic!("{ctx}: V2 vs V1 cell mismatch: {a:?} vs {b:?}"),
    };

    let _force_cold = prefetch::force_cold_guard();

    for &name in &profiles {
        let p = Params::builtin(name, None).unwrap();
        let tt_v1 = pool_v1.turn_table_for(&g, &p).unwrap();
        let tt_v2 = pool_v2.turn_table_for(&g, &p).unwrap();
        assert_eq!(tt_v2.format_version(), 2);
        assert!(tt_v2.down.is_none());
        assert!(tt_v2.mapping().is_some());
        let m_v1 = Metric::lazy(&g, p.clone()).with_turn_table(Some(tt_v1.clone()));
        let m_v2 = Metric::lazy(&g, p).with_turn_table(Some(tt_v2.clone()));

        let mut q_v1 = Query::default();
        let mut q_off = Query::default();
        let mut q_on = Query::default();
        let before_q = prefetch::stats();
        for (i, (sa, sb)) in pairs.iter().enumerate() {
            prefetch::set_enabled(false);
            let r_v1 = q_v1.route(&tt_v1, &g, &m_v1, sa, sb, &ctrl);
            let r_off = q_off.route(&tt_v2, &g, &m_v2, sa, sb, &ctrl);
            #[cfg(unix)]
            if i % 10 == 0 {
                evict_tt_hier(&tt_v2);
            }
            prefetch::set_enabled(true);
            let r_on = q_on.route(&tt_v2, &g, &m_v2, sa, sb, &ctrl);

            // Bit-identical between V2 warm DFS and V2 cold wavefront!
            match (&r_off, &r_on) {
                (QueryResult::Found(a), QueryResult::Found(b)) => {
                    assert_eq!(a.weight.to_bits(), b.weight.to_bits(), "V2 {name} pair {i} weight");
                    assert_eq!(a.des, b.des, "V2 {name} pair {i} des");
                    assert_eq!(a.same_edge, b.same_edge);
                    assert_eq!(a.settled, b.settled);
                }
                (QueryResult::NoRoute { settled: a }, QueryResult::NoRoute { settled: b }) => assert_eq!(a, b),
                (QueryResult::Fallback { reason: ra, settled: sa_c }, QueryResult::Fallback { reason: rb, settled: sb_c }) => {
                    assert_eq!((ra, sa_c), (rb, sb_c));
                }
                _ => panic!("V2 {name} pair {i} off/on variant mismatch"),
            }
            // Exact parity against V1!
            match (r_v1, r_on) {
                (QueryResult::Found(a), QueryResult::Found(b)) => {
                    close(f64::from(b.weight), f64::from(a.weight), &format!("V2 vs V1 {name} pair {i}"));
                }
                (QueryResult::NoRoute { .. }, QueryResult::NoRoute { .. }) => {}
                (QueryResult::Fallback { reason: ra, .. }, QueryResult::Fallback { reason: rb, .. }) => assert_eq!(ra, rb),
                _ => panic!("V2 vs V1 {name} pair {i} variant mismatch"),
            }
        }
        let after_q = prefetch::stats();
        #[cfg(unix)]
        assert!(
            after_q.waves > before_q.waves && after_q.bytes > before_q.bytes,
            "V2 {name}: forced-cold Query::route must emit prefetch waves & bytes: {before_q:?} -> {after_q:?}"
        );

        // SharedForwardQuery: 1xN, Nx1, bounded 1xN, bounded Nx1 (exercises UnpackCache with 12 targets!).
        let mut sh_v1 = SharedForwardQuery::default();
        let mut sh_off = SharedForwardQuery::default();
        let mut sh_on = SharedForwardQuery::default();
        let mut c_v1 = vec![MatrixCell::Unreachable; targets.len()];
        let mut c_off = vec![MatrixCell::Unreachable; targets.len()];
        let mut c_on = vec![MatrixCell::Unreachable; targets.len()];
        let before_sh = prefetch::stats();
        for (si, src) in sources.iter().enumerate() {
            prefetch::set_enabled(false);
            sh_v1.one_to_many(&tt_v1, &g, &m_v1, src, &targets, &ctrl, &mut c_v1).unwrap();
            sh_off.one_to_many(&tt_v2, &g, &m_v2, src, &targets, &ctrl, &mut c_off).unwrap();
            prefetch::set_enabled(true);
            sh_on.one_to_many(&tt_v2, &g, &m_v2, src, &targets, &ctrl, &mut c_on).unwrap();
            for ti in 0..targets.len() {
                assert_cell_bits(&format!("V2 {name} shared 1xN ({si},{ti})"), c_off[ti], c_on[ti]);
                assert_cell_close(&format!("V2 vs V1 {name} shared 1xN ({si},{ti})"), c_v1[ti], c_on[ti]);
            }
            // Bounded variant (detours limit).
            let bound = 600.0f32;
            prefetch::set_enabled(false);
            sh_v1.one_to_many_bounded(&tt_v1, &g, &m_v1, src, &targets, bound, &ctrl, &mut c_v1).unwrap();
            prefetch::set_enabled(true);
            sh_on.one_to_many_bounded(&tt_v2, &g, &m_v2, src, &targets, bound, &ctrl, &mut c_on).unwrap();
            for ti in 0..targets.len() {
                assert_cell_close(&format!("V2 vs V1 {name} shared 1xN bounded ({si},{ti})"), c_v1[ti], c_on[ti]);
            }
        }
        let mut m2o_v1 = vec![MatrixCell::Unreachable; sources.len()];
        let mut m2o_off = vec![MatrixCell::Unreachable; sources.len()];
        let mut m2o_on = vec![MatrixCell::Unreachable; sources.len()];
        for (ti, dst) in targets.iter().enumerate() {
            prefetch::set_enabled(false);
            sh_v1.many_to_one(&tt_v1, &g, &m_v1, &sources, dst, &ctrl, &mut m2o_v1).unwrap();
            sh_off.many_to_one(&tt_v2, &g, &m_v2, &sources, dst, &ctrl, &mut m2o_off).unwrap();
            prefetch::set_enabled(true);
            sh_on.many_to_one(&tt_v2, &g, &m_v2, &sources, dst, &ctrl, &mut m2o_on).unwrap();
            for si in 0..sources.len() {
                assert_cell_bits(&format!("V2 {name} shared Nx1 ({si},{ti})"), m2o_off[si], m2o_on[si]);
                assert_cell_close(&format!("V2 vs V1 {name} shared Nx1 ({si},{ti})"), m2o_v1[si], m2o_on[si]);
            }
            let bound = 600.0f32;
            prefetch::set_enabled(false);
            sh_v1.many_to_one_bounded(&tt_v1, &g, &m_v1, &sources, dst, bound, &ctrl, &mut m2o_v1).unwrap();
            prefetch::set_enabled(true);
            sh_on.many_to_one_bounded(&tt_v2, &g, &m_v2, &sources, dst, bound, &ctrl, &mut m2o_on).unwrap();
            for si in 0..sources.len() {
                assert_cell_close(&format!("V2 vs V1 {name} shared Nx1 bounded ({si},{ti})"), m2o_v1[si], m2o_on[si]);
            }
        }
        let after_sh = prefetch::stats();
        #[cfg(unix)]
        assert!(
            after_sh.waves > before_sh.waves && after_sh.bytes > before_sh.bytes,
            "V2 {name}: forced-cold SharedForwardQuery must emit prefetch waves & bytes"
        );

        // TurnTableTargetSelection + TurnTableRphastQuery (`one_to_many`, `one_to_many_costs`, `many_to_many`).
        let before_sel = prefetch::stats();
        prefetch::set_enabled(false);
        let sel_v1 = TurnTableTargetSelection::new(&tt_v1, &g, &m_v1, &targets, &ctrl).unwrap();
        let sel_off = TurnTableTargetSelection::new(&tt_v2, &g, &m_v2, &targets, &ctrl).unwrap();
        prefetch::set_enabled(true);
        let sel_on = TurnTableTargetSelection::new(&tt_v2, &g, &m_v2, &targets, &ctrl).unwrap();
        let after_sel = prefetch::stats();
        #[cfg(unix)]
        assert!(
            after_sel.waves > before_sel.waves && after_sel.bytes > before_sel.bytes,
            "V2 {name}: forced-cold TurnTableTargetSelection must emit prefetch waves & bytes"
        );

        let mut rp_v1 = TurnTableRphastQuery::default();
        let mut rp_off = TurnTableRphastQuery::default();
        let mut rp_on = TurnTableRphastQuery::default();
        let mut costs_v1 = vec![0.0f32; targets.len()];
        let mut costs_off = vec![0.0f32; targets.len()];
        let mut costs_on = vec![0.0f32; targets.len()];
        let before_rp = prefetch::stats();
        for (si, src) in sources.iter().enumerate() {
            prefetch::set_enabled(false);
            rp_v1.one_to_many(&tt_v1, &g, &m_v1, &sel_v1, src, &ctrl, &mut c_v1).unwrap();
            rp_v1.one_to_many_costs(&tt_v1, &g, &m_v1, &sel_v1, src, &mut costs_v1);
            rp_off.one_to_many(&tt_v2, &g, &m_v2, &sel_off, src, &ctrl, &mut c_off).unwrap();
            rp_off.one_to_many_costs(&tt_v2, &g, &m_v2, &sel_off, src, &mut costs_off);
            prefetch::set_enabled(true);
            rp_on.one_to_many(&tt_v2, &g, &m_v2, &sel_on, src, &ctrl, &mut c_on).unwrap();
            rp_on.one_to_many_costs(&tt_v2, &g, &m_v2, &sel_on, src, &mut costs_on);
            for ti in 0..targets.len() {
                assert_cell_bits(&format!("V2 {name} rphast 1xN ({si},{ti})"), c_off[ti], c_on[ti]);
                assert_cell_close(&format!("V2 vs V1 {name} rphast 1xN ({si},{ti})"), c_v1[ti], c_on[ti]);
                assert_eq!(costs_off[ti].to_bits(), costs_on[ti].to_bits(), "V2 {name} rphast cost ({si},{ti})");
                if costs_v1[ti].is_finite() {
                    close(f64::from(costs_on[ti]), f64::from(costs_v1[ti]), &format!("V2 vs V1 {name} rphast cost"));
                } else {
                    assert!(!costs_on[ti].is_finite());
                }
            }
        }
        let (mat_v1, _) = rp_v1.many_to_many(&tt_v1, &g, &m_v1, &sel_v1, &sources, &ctrl).unwrap();
        let (mat_v2, _) = rp_on.many_to_many(&tt_v2, &g, &m_v2, &sel_on, &sources, &ctrl).unwrap();
        assert_eq!(mat_v1.len(), mat_v2.len());
        for (idx, (&a, &b)) in mat_v1.iter().zip(&mat_v2).enumerate() {
            assert_cell_close(&format!("V2 vs V1 {name} many_to_many[{idx}]"), a, b);
        }
        let after_rp = prefetch::stats();
        #[cfg(unix)]
        assert!(
            after_rp.waves > before_rp.waves && after_rp.bytes > before_rp.bytes,
            "V2 {name}: forced-cold TurnTableRphastQuery must emit prefetch waves & bytes"
        );
    }

    assert!(pool_v2.order.get().is_none(), "V2 prefetch/matrix/rphast must never allocate Pool::order");
    let _ = std::fs::remove_dir_all(&dir_v1);
    let _ = std::fs::remove_dir_all(&dir_v2);
}

/// Real Missouri release-mode end-to-end parity proof & Warm / Full-Cold /
/// Hot-Prefix-Resident benchmarks for `SWTTCH02` vs `SWTTCH01` and A*.
///
/// Run with:
/// `SIDEWINDER_BENCH_GRAPH=/path/to/missouri.swmap SIDEWINDER_BENCH_SCRATCH=/tmp/dir cargo test --release --locked --test integration turn_table_cch::swttch02_missouri_parity_and_cold_benchmarks -- --ignored --nocapture`
#[test]
#[ignore = "requires local .swmap graph via SIDEWINDER_BENCH_GRAPH"]
fn swttch02_missouri_parity_and_cold_benchmarks() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::customize::TopologyPrep;
    use sidewinder_core::hierarchy::turn_table::{
        self, MatrixCell, Query, QueryResult, SharedForwardQuery, TtFormat, TurnTableRphastQuery, TurnTableTargetSelection, prefetch,
    };
    use sidewinder_core::hierarchy::{self};
    use sidewinder_core::search::SearchControl;
    use sidewinder_core::sections::resident;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};
    use std::time::Instant;

    struct RestorePrefetch;
    impl Drop for RestorePrefetch {
        fn drop(&mut self) {
            prefetch::set_enabled(true);
        }
    }
    let _guard = RestorePrefetch;

    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH to .swmap path"));
    let hier_path = PathBuf::from(format!("{}.hier", graph_path.display()));
    let work_dir = match std::env::var("SIDEWINDER_BENCH_SCRATCH") {
        Ok(p) => PathBuf::from(p),
        Err(_) => scratch_dir("swttch02-mo"),
    };
    std::fs::create_dir_all(&work_dir).unwrap();

    let g = Box::leak(Box::new(graph::load(&graph_path).expect("load .swmap")));
    let h_loaded = hierarchy::load(&hier_path, g).expect("load .swmap.hier");
    let hierarchy_id = h_loaded.id().to_string();
    let h = Arc::new(h_loaded.hierarchy);
    let down = Arc::new(h_loaded.down.expect(".hier must have down for V1 comparison"));
    let prep = TopologyPrep::new(&h);
    let ctrl = SearchControl::unlimited();

    let measure_route = |m_base: &Metric, des: &[u32], src: &sidewinder_core::search::Snap, dst: &sidewinder_core::search::Snap| -> (f64, f64) {
        if des.len() == 1 {
            let de = des[0];
            let s = if de & 1 == 0 { dst.frac - src.frac } else { src.frac - dst.frac };
            return (f64::from(g.edge_len((de >> 1) as usize)) * s, f64::from(m_base.seconds(de)) * s);
        }
        let s0 = if des[0] & 1 == 0 { 1.0 - src.frac } else { src.frac };
        let mut dist = f64::from(g.edge_len((des[0] >> 1) as usize)) * s0;
        let mut secs = f64::from(m_base.seconds(des[0])) * s0;
        let last = des.len() - 1;
        for i in 0..last {
            secs += f64::from(m_base.turn(des[i], des[i + 1]));
            if i + 1 < last {
                dist += f64::from(g.edge_len((des[i + 1] >> 1) as usize));
                secs += f64::from(m_base.seconds(des[i + 1]));
            }
        }
        let sk = if des[last] & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
        dist += f64::from(g.edge_len((des[last] >> 1) as usize)) * sk;
        secs += f64::from(m_base.seconds(des[last])) * sk;
        (dist, secs)
    };

    let touch_slice = |bytes: &[u8]| {
        let sum = bytes.iter().step_by(4096).fold(0u8, |acc, &b| acc.wrapping_add(b));
        std::hint::black_box(sum);
    };

    let mut rng = 0x577C_0202_CAFE_BABEu64;
    let mut next_u64 = || {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        rng
    };

    // Build temp V1 & V2 `.tt` files for direct, safer, car into `work_dir`.
    let mut built_paths: Vec<PathBuf> = Vec::new();
    let mut v1_tables = Vec::new();
    let mut v2_tables = Vec::new();
    let mut v2_orders = Vec::new();

    for &name in &["direct", "safer", "car"] {
        let params = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &params).unwrap();
        let p_v1 = work_dir.join(format!("bench-v1-{name}.tt"));
        let p_v2 = work_dir.join(format!("bench-v2-{name}.tt"));
        let rep1 = turn_table::customize::customize_to_file_with_prep_format(
            &p_v1,
            g,
            &h,
            &hierarchy_id,
            &prof,
            true,
            TtFormat::V1,
            &prep,
            &serde_json::json!({}),
            Some(&work_dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let rep2 = turn_table::customize::customize_to_file_with_prep_format(
            &p_v2,
            g,
            &h,
            &hierarchy_id,
            &prof,
            true,
            TtFormat::V2 {
                hot_min: turn_table::DEFAULT_HOT_MIN,
            },
            &prep,
            &serde_json::json!({}),
            Some(&work_dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        built_paths.push(p_v1.clone());
        built_paths.push(p_v2.clone());

        let l1 = turn_table::load_verified(&p_v1, g, &hierarchy_id, Arc::clone(&h), Some(Arc::clone(&down)), Arc::new(OnceLock::new())).unwrap();
        let v2_ord = Arc::new(OnceLock::new());
        let l2 = turn_table::load_verified(&p_v2, g, &hierarchy_id, Arc::clone(&h), None, Arc::clone(&v2_ord)).unwrap();
        assert_eq!(l2.table.format_version(), 2);
        assert!(l2.table.down.is_none());
        assert!(v2_ord.get().is_none());
        let pin = l2.table.hot_pin_ranges().unwrap();
        eprintln!(
            "Built Missouri {name}: V1={:.2} MB, V2={:.2} MB, V2_hot_prefix={:.2} MB ({} hot junctions)",
            rep1.file_bytes as f64 / 1e6,
            rep2.file_bytes as f64 / 1e6,
            pin.total_bytes() as f64 / 1e6,
            rep2.hot_count,
        );
        v1_tables.push((name, params.clone(), l1.table));
        v2_tables.push((name, params, l2.table));
        v2_orders.push(v2_ord);
    }

    // -------------------------------------------------------------------------
    // PART A: 1,500 routes (500/profile) + 600 RPHAST/Shared cells + 100 car enclaves + 300 detours
    // -------------------------------------------------------------------------
    let mut total_routes = 0usize;
    let mut total_rphast_cells = 0usize;
    let mut total_detour_evals = 0usize;
    let mut total_enclaves = 0usize;

    for idx in 0..3 {
        let (name, ref params, ref tt_v1) = v1_tables[idx];
        let (_, _, ref tt_v2) = v2_tables[idx];
        let m_base = Metric::lazy(g, params.clone());
        let m_v1 = m_base.clone().with_turn_table(Some(Arc::clone(tt_v1)));
        let m_v2 = m_base.clone().with_turn_table(Some(Arc::clone(tt_v2)));
        let mut s_astar = Search::new(g);
        let mut s_v1 = Search::new(g);
        let mut s_v2 = Search::new(g);

        let usable_edges: Vec<u32> = (0..g.n_edges() as u32)
            .filter(|&e| turn_table::public_weight(g, &m_base, e * 2).is_finite() || turn_table::public_weight(g, &m_base, e * 2 + 1).is_finite())
            .collect();

        // 500 random trips vs SWTTCH01 & A*
        let (mut used, mut reached, mut via_fb, mut no_pub, mut inelig) = (0usize, 0usize, 0usize, 0usize, 0usize);
        for i in 0..500usize {
            let se = usable_edges[(next_u64() as usize) % usable_edges.len()];
            let de = usable_edges[(next_u64() as usize) % usable_edges.len()];
            let sf = 0.1 + ((next_u64() >> 32) as f64 / u32::MAX as f64) * 0.8;
            let df = 0.1 + ((next_u64() >> 32) as f64 / u32::MAX as f64) * 0.8;
            let src = at(g, se, sf);
            let dst = at(g, de, df);

            let want = s_astar.route(g, &m_base, &src, &dst);
            let r1 = s_v1.route(g, &m_v1, &src, &dst);
            let r2 = s_v2.route(g, &m_v2, &src, &dst);
            assert_ne!(s_v2.last_turn_table, Outcome::UnpackFallback, "V2 {name} trip {i} UnpackFallback!");
            match s_v2.last_turn_table {
                Outcome::Used => used += 1,
                Outcome::ViaBanFallback => via_fb += 1,
                Outcome::NoPublicRoute => no_pub += 1,
                Outcome::Ineligible => inelig += 1,
                Outcome::UnpackFallback => unreachable!(),
            }
            match (&want, &r1, &r2) {
                (Some(w), Some(g1), Some(g2)) => {
                    reached += 1;
                    let tol = (f64::from(w.weight.abs()) * 1e-4).max(1e-2);
                    assert!((f64::from(g2.weight) - f64::from(w.weight)).abs() <= tol, "V2 vs A* {name} {i}");
                    assert!((f64::from(g2.weight) - f64::from(g1.weight)).abs() <= tol, "V2 vs V1 {name} {i}");
                    let (d1, t1) = measure_route(&m_base, &g1.des, &src, &dst);
                    let (d2, t2) = measure_route(&m_base, &g2.des, &src, &dst);
                    if g2.des == g1.des {
                        assert!((d2 - d1).abs() <= 1e-3 && (t2 - t1).abs() <= 1e-3);
                    }
                }
                (None, None, None) => {}
                _ => panic!("V2 {name} trip {i} reachability mismatch"),
            }
            total_routes += 1;
        }

        // 200 RPHAST + SharedForward cells (10 x 20)
        let sources: Vec<_> = (0..10).map(|_| at(g, usable_edges[(next_u64() as usize) % usable_edges.len()], 0.5)).collect();
        let targets: Vec<_> = (0..20).map(|_| at(g, usable_edges[(next_u64() as usize) % usable_edges.len()], 0.5)).collect();
        let sel1 = TurnTableTargetSelection::new(tt_v1, g, &m_v1, &targets, &ctrl).unwrap();
        let sel2 = TurnTableTargetSelection::new(tt_v2, g, &m_v2, &targets, &ctrl).unwrap();
        let mut rp1 = TurnTableRphastQuery::default();
        let mut rp2 = TurnTableRphastQuery::default();
        let mut sh1 = SharedForwardQuery::default();
        let mut sh2 = SharedForwardQuery::default();
        let mut c_rp1 = vec![MatrixCell::Unreachable; targets.len()];
        let mut c_rp2 = vec![MatrixCell::Unreachable; targets.len()];
        let mut c_sh2 = vec![MatrixCell::Unreachable; targets.len()];
        let mut costs1 = vec![0.0f32; targets.len()];
        let mut costs2 = vec![0.0f32; targets.len()];
        for (si, src) in sources.iter().enumerate() {
            rp1.one_to_many(tt_v1, g, &m_v1, &sel1, src, &ctrl, &mut c_rp1).unwrap();
            rp2.one_to_many(tt_v2, g, &m_v2, &sel2, src, &ctrl, &mut c_rp2).unwrap();
            sh2.one_to_many(tt_v2, g, &m_v2, src, &targets, &ctrl, &mut c_sh2).unwrap();
            rp1.one_to_many_costs(tt_v1, g, &m_v1, &sel1, src, &mut costs1);
            rp2.one_to_many_costs(tt_v2, g, &m_v2, &sel2, src, &mut costs2);
            for ti in 0..targets.len() {
                assert!(!matches!(c_rp2[ti], MatrixCell::Fallback(Outcome::UnpackFallback)));
                assert!(!matches!(c_sh2[ti], MatrixCell::Fallback(Outcome::UnpackFallback)));
                if costs1[ti].is_finite() {
                    let tol = (f64::from(costs1[ti].abs()) * 1e-4).max(1e-2);
                    assert!((f64::from(costs2[ti]) - f64::from(costs1[ti])).abs() <= tol);
                } else {
                    assert!(!costs2[ti].is_finite());
                }
                match (c_rp1[ti], c_rp2[ti], c_sh2[ti]) {
                    (MatrixCell::Reached { cost: a, .. }, MatrixCell::Reached { cost: b, .. }, MatrixCell::Reached { cost: c, .. }) => {
                        let tol = (f64::from(a.abs()) * 1e-4).max(1e-2);
                        assert!((f64::from(b) - f64::from(a)).abs() <= tol, "{name} rp2 vs rp1 ({si},{ti})");
                        assert!((f64::from(c) - f64::from(a)).abs() <= tol, "{name} sh2 vs rp1 ({si},{ti})");
                    }
                    (MatrixCell::Unreachable, MatrixCell::Unreachable, MatrixCell::Unreachable)
                    | (MatrixCell::Fallback(_), MatrixCell::Fallback(_), MatrixCell::Fallback(_)) => {}
                    _ => panic!("{name} matrix cell mismatch ({si},{ti}): {:?} {:?} {:?}", c_rp1[ti], c_rp2[ti], c_sh2[ti]),
                }
                total_rphast_cells += 1;
            }
        }

        // Detours (`one_to_many_bounded` + `many_to_one_bounded`: 5 trips x 20 stops = 100 evals/profile)
        let mut f1 = vec![MatrixCell::Unreachable; targets.len()];
        let mut f2 = vec![MatrixCell::Unreachable; targets.len()];
        let mut b1 = vec![MatrixCell::Unreachable; targets.len()];
        let mut b2 = vec![MatrixCell::Unreachable; targets.len()];
        for trip in 0..5 {
            let sa = &sources[trip];
            let sb = &sources[trip + 5];
            let limit = 3600.0f32;
            sh1.one_to_many_bounded(tt_v1, g, &m_v1, sa, &targets, limit, &ctrl, &mut f1).unwrap();
            sh2.one_to_many_bounded(tt_v2, g, &m_v2, sa, &targets, limit, &ctrl, &mut f2).unwrap();
            sh1.many_to_one_bounded(tt_v1, g, &m_v1, &targets, sb, limit, &ctrl, &mut b1).unwrap();
            sh2.many_to_one_bounded(tt_v2, g, &m_v2, &targets, sb, limit, &ctrl, &mut b2).unwrap();
            for ti in 0..targets.len() {
                for (a, b) in [(f1[ti], f2[ti]), (b1[ti], b2[ti])] {
                    match (a, b) {
                        (MatrixCell::Reached { cost: ca, .. }, MatrixCell::Reached { cost: cb, .. }) => {
                            let tol = (f64::from(ca.abs()) * 1e-4).max(1e-2);
                            assert!((f64::from(cb) - f64::from(ca)).abs() <= tol);
                        }
                        (MatrixCell::Unreachable, MatrixCell::Unreachable) | (MatrixCell::Fallback(_), MatrixCell::Fallback(_)) => {}
                        _ => panic!("{name} detour mismatch: {a:?} vs {b:?}"),
                    }
                }
                total_detour_evals += 1;
            }
        }

        // 100 private-end car enclave trips on V2 (`down: None`) vs V1 & A*
        if name == "car" {
            let priv_edges: Vec<u32> = g
                .car_ends
                .iter()
                .map(|r| r[0])
                .filter(|&e| sidewinder_core::car::usable(g, e * 2) || sidewinder_core::car::usable(g, e * 2 + 1))
                .collect();
            let pub_edges: Vec<u32> = (0..g.n_edges() as u32)
                .filter(|&e| {
                    sidewinder_core::car::area_of(g, e).is_none() && (sidewinder_core::car::usable(g, e * 2) || sidewinder_core::car::usable(g, e * 2 + 1))
                })
                .collect();
            let (mut enc_used, mut enc_reached) = (0usize, 0usize);
            for i in 0..100usize {
                let (se, de) = match i % 3 {
                    0 => (
                        priv_edges[(next_u64() as usize) % priv_edges.len()],
                        pub_edges[(next_u64() as usize) % pub_edges.len()],
                    ),
                    1 => (
                        pub_edges[(next_u64() as usize) % pub_edges.len()],
                        priv_edges[(next_u64() as usize) % priv_edges.len()],
                    ),
                    _ => (
                        priv_edges[(next_u64() as usize) % priv_edges.len()],
                        priv_edges[(next_u64() as usize) % priv_edges.len()],
                    ),
                };
                let src = at(g, se, 0.5);
                let dst = at(g, de, 0.5);
                let want = s_astar.route(g, &m_base, &src, &dst);
                let r1 = s_v1.route(g, &m_v1, &src, &dst);
                let r2 = s_v2.route(g, &m_v2, &src, &dst);
                assert_ne!(s_v2.last_turn_table, Outcome::UnpackFallback, "V2 car enclave {i} UnpackFallback");
                if s_v2.last_turn_table == Outcome::Used {
                    enc_used += 1;
                }
                match (&want, &r1, &r2) {
                    (Some(w), Some(g1), Some(g2)) => {
                        enc_reached += 1;
                        let tol = (f64::from(w.weight.abs()) * 1e-4).max(1e-2);
                        assert!((f64::from(g2.weight) - f64::from(w.weight)).abs() <= tol);
                        assert!((f64::from(g2.weight) - f64::from(g1.weight)).abs() <= tol);
                    }
                    (None, None, None) => {}
                    _ => panic!("V2 car enclave {i} reachability mismatch"),
                }
                total_enclaves += 1;
            }
            eprintln!("Missouri car enclaves (V2 down=None): {total_enclaves} trips ({enc_reached} reached, {enc_used} Used, 0 UnpackFallback)");
        }

        assert!(v2_orders[idx].get().is_none(), "V2 {name} must leave order unallocated after all parity checks");
        eprintln!(
            "Missouri {name} parity (V2 down=None, order=None): 500 routes ({reached} reached, Used={used}, ViaBan={via_fb}, NoPub={no_pub}, Inelig={inelig}, 0 UnpackFallback) + 200 RPHAST/Shared + 100 Detours = 100% EXACT"
        );
    }
    assert_eq!(total_routes, 1500);
    assert_eq!(total_rphast_cells, 600);
    assert_eq!(total_enclaves, 100);
    assert_eq!(total_detour_evals, 300);

    // -------------------------------------------------------------------------
    // PART B: Warm, Full-Cold, and Hot-Prefix-Resident Benchmarks
    //         (`direct` & `car`, 5 km & 200 km, 15 trips/bucket, prefetch OFF vs ON)
    // -------------------------------------------------------------------------
    let swmap_secs = g.pinned_sections();
    let swmap_total_bytes: f64 = swmap_secs.iter().map(|s| s.len() as f64).sum();
    let hier_map = h.up_head.mapping().expect("mmap .hier");

    let sample_bucket =
        |m_base: &Metric, lo_m: f64, hi_m: f64, count: usize, rng_state: &mut u64| -> Vec<(sidewinder_core::search::Snap, sidewinder_core::search::Snap)> {
            let usable: Vec<u32> = (0..g.n_edges() as u32)
                .filter(|&e| {
                    (!m_base.is_car() || sidewinder_core::car::area_of(g, e).is_none())
                        && (turn_table::public_weight(g, m_base, e * 2).is_finite() || turn_table::public_weight(g, m_base, e * 2 + 1).is_finite())
                })
                .collect();
            let mut next = || {
                *rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *rng_state
            };
            let mut out = Vec::with_capacity(count);
            let mut q_check = Query::default();
            while out.len() < count {
                let e1 = usable[(next() as usize) % usable.len()];
                let s1 = at(g, e1, 0.5);
                for _ in 0..400 {
                    let e2 = usable[(next() as usize) % usable.len()];
                    let s2 = at(g, e2, 0.5);
                    let d = graph::haversine(s1.point, s2.point);
                    if d >= lo_m && d <= hi_m {
                        // Verify public route exists without via-ban fallback so every bench trip measures TT-CCH.
                        let (_, _, tt_v2) = if m_base.is_car() { &v2_tables[2] } else { &v2_tables[0] };
                        let m_chk = m_base.clone().with_turn_table(Some(Arc::clone(tt_v2)));
                        if matches!(q_check.route(tt_v2, g, &m_chk, &s1, &s2, &ctrl), QueryResult::Found(_)) {
                            out.push((s1, s2));
                            break;
                        }
                    }
                }
            }
            out
        };

    #[derive(Clone, Copy)]
    enum ResidencyMode {
        Warm,
        FullCold,
        PinnedSwmap,
        HotPrefixResident,
    }

    let run_bench = |label: &str,
                     tt: &Arc<turn_table::TurnTable>,
                     m: &Metric,
                     trips: &[(sidewinder_core::search::Snap, sidewinder_core::search::Snap)],
                     mode: ResidencyMode,
                     pf_on: bool| {
        prefetch::set_enabled(pf_on);
        let tt_map = tt.mapping().expect("mmap .tt");
        let mut q = Query::default();

        // Warm up once for Warm mode.
        if matches!(mode, ResidencyMode::Warm) {
            for (sa, sb) in trips {
                let _ = q.route(tt, g, m, sa, sb, &ctrl);
            }
        }

        let mut climb_us = Vec::with_capacity(trips.len());
        let mut total_us = Vec::with_capacity(trips.len());
        let mut swmap_kib = Vec::with_capacity(trips.len());
        let mut hier_kib = Vec::with_capacity(trips.len());
        let mut tt_kib = Vec::with_capacity(trips.len());

        let pf_before = prefetch::stats();
        for (sa, sb) in trips {
            #[cfg(unix)]
            match mode {
                ResidencyMode::Warm => {}
                ResidencyMode::FullCold => {
                    for s in &swmap_secs {
                        evict_slice(s);
                    }
                    evict_slice(&hier_map[..]);
                    evict_slice(&tt_map[..]);
                }
                ResidencyMode::PinnedSwmap => {
                    evict_slice(&hier_map[..]);
                    evict_slice(&tt_map[..]);
                    for s in &swmap_secs {
                        touch_slice(s);
                    }
                }
                ResidencyMode::HotPrefixResident => {
                    for s in &swmap_secs {
                        evict_slice(s);
                    }
                    evict_slice(&hier_map[..]);
                    evict_slice(&tt_map[..]);
                    touch_slice(bytemuck::cast_slice(&h.rank));
                    if let Some(pin) = tt.hot_pin_ranges() {
                        touch_slice(pin.hot_ranks);
                        touch_slice(pin.hot_rank_pos);
                        touch_slice(pin.block_off);
                        touch_slice(pin.rec_rel);
                        touch_slice(pin.records);
                    }
                }
            }

            let r_sw_0 = resident(&swmap_secs);
            let r_hi_0 = resident(&[&hier_map[..]]);
            let r_tt_0 = resident(&[&tt_map[..]]);

            let t0 = Instant::now();
            let (res, c_ns, _u_ns) = q.route_timed(tt, g, m, sa, sb, &ctrl);
            let tot_ns = t0.elapsed().as_nanos() as u64;
            assert!(matches!(res, QueryResult::Found(_)), "{label}: expected Found");

            let r_sw_1 = resident(&swmap_secs);
            let r_hi_1 = resident(&[&hier_map[..]]);
            let r_tt_1 = resident(&[&tt_map[..]]);

            climb_us.push(c_ns as f64 / 1_000.0);
            total_us.push(tot_ns as f64 / 1_000.0);
            swmap_kib.push(((r_sw_1 - r_sw_0).max(0.0) * swmap_total_bytes) / 1024.0);
            hier_kib.push(((r_hi_1 - r_hi_0).max(0.0) * hier_map.len() as f64) / 1024.0);
            tt_kib.push(((r_tt_1 - r_tt_0).max(0.0) * tt_map.len() as f64) / 1024.0);
        }
        let pf_after = prefetch::stats();

        climb_us.sort_by(f64::total_cmp);
        total_us.sort_by(f64::total_cmp);
        let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let med = |v: &[f64]| v[v.len() / 2];
        let p95 = |v: &[f64]| v[((v.len() * 95) / 100).min(v.len() - 1)];
        let d_sw = avg(&swmap_kib);
        let d_hi = avg(&hier_kib);
        let d_tt = avg(&tt_kib);
        let waves = pf_after.waves.saturating_sub(pf_before.waves);
        let pf_mb = pf_after.bytes.saturating_sub(pf_before.bytes) as f64 / (1024.0 * 1024.0);
        eprintln!(
            "BENCH | {label:<42} | climb p50={:7.2}ms avg={:7.2}ms | total p50={:7.2}ms avg={:7.2}ms p95={:7.2}ms | faulted KiB/q: swmap={:6.0} hier={:5.0} tt={:6.0} total={:6.0} | pf_waves={waves} ({pf_mb:.1} MiB)",
            med(&climb_us) / 1000.0,
            avg(&climb_us) / 1000.0,
            med(&total_us) / 1000.0,
            avg(&total_us) / 1000.0,
            p95(&total_us) / 1000.0,
            d_sw,
            d_hi,
            d_tt,
            d_sw + d_hi + d_tt,
        );
    };

    let mut bench_rng = 0xBEEF_1234_5678_9ABCu64;
    eprintln!("\n=== Missouri SWTTCH01 vs SWTTCH02 Warm / Full-Cold / Hot-Prefix-Resident Benchmarks (15 trips/bucket) ===");
    for &(idx, prof_name) in &[(0usize, "direct"), (2usize, "car")] {
        let (_, ref params, ref tt_v1) = v1_tables[idx];
        let (_, _, ref tt_v2) = v2_tables[idx];
        let m_base = Metric::lazy(g, params.clone());
        let m_v1 = m_base.clone().with_turn_table(Some(Arc::clone(tt_v1)));
        let m_v2 = m_base.clone().with_turn_table(Some(Arc::clone(tt_v2)));

        for &(bname, lo_m, hi_m) in &[("5km", 4_000.0, 6_000.0), ("200km", 180_000.0, 220_000.0)] {
            let trips = sample_bucket(&m_base, lo_m, hi_m, 15, &mut bench_rng);
            eprintln!("--- Profile: {prof_name}, Bucket: {bname} ({} trips) ---", trips.len());
            run_bench(&format!("{prof_name} {bname} V1 Warm"), tt_v1, &m_v1, &trips, ResidencyMode::Warm, true);
            run_bench(&format!("{prof_name} {bname} V2 Warm"), tt_v2, &m_v2, &trips, ResidencyMode::Warm, true);
            run_bench(
                &format!("{prof_name} {bname} V1 Full-Cold pf=OFF"),
                tt_v1,
                &m_v1,
                &trips,
                ResidencyMode::FullCold,
                false,
            );
            run_bench(
                &format!("{prof_name} {bname} V1 Full-Cold pf=ON"),
                tt_v1,
                &m_v1,
                &trips,
                ResidencyMode::FullCold,
                true,
            );
            run_bench(
                &format!("{prof_name} {bname} V1 Pinned-swmap pf=ON"),
                tt_v1,
                &m_v1,
                &trips,
                ResidencyMode::PinnedSwmap,
                true,
            );
            run_bench(
                &format!("{prof_name} {bname} V2 Full-Cold pf=OFF"),
                tt_v2,
                &m_v2,
                &trips,
                ResidencyMode::FullCold,
                false,
            );
            run_bench(
                &format!("{prof_name} {bname} V2 Full-Cold pf=ON"),
                tt_v2,
                &m_v2,
                &trips,
                ResidencyMode::FullCold,
                true,
            );
            run_bench(
                &format!("{prof_name} {bname} V2 Hot-Res pf=OFF"),
                tt_v2,
                &m_v2,
                &trips,
                ResidencyMode::HotPrefixResident,
                false,
            );
            run_bench(
                &format!("{prof_name} {bname} V2 Hot-Res pf=ON"),
                tt_v2,
                &m_v2,
                &trips,
                ResidencyMode::HotPrefixResident,
                true,
            );
        }
        assert!(v2_orders[idx].get().is_none(), "V2 {prof_name} must leave order unallocated after benchmarks");
    }

    // Delete temporary `.tt` files immediately after completion!
    drop(v1_tables);
    drop(v2_tables);
    for p in built_paths {
        let _ = std::fs::remove_file(&p);
    }
}

/// Comprehensive exactness + differential parity tests for Zero-Touch
/// Turn-Table CCH optimality certification across BOTH `SWTTCH01` (V1) and
/// `SWTTCH02` (V2) formats:
/// - `car` + `avoidTolls` / `avoidFerries` / `motorways: 0.25` / `car-no-highways`
/// - `safer`, `direct`, `car` + soft and hard `avoid` overlays (off-route hit,
///   on-route fallback, hard-blocked snap edge, same-edge)
/// - `safer` + `newRider` / `parks: 0.5` / `turns: 0.5`, `direct` + `parks: 0.5`
/// - Combined certifying TT + overlay, car enclave + `avoidTolls` & overlay,
///   `Planner::plan_capped`, via-ban fallback, unreachable `NoRoute`, pool
///   tightest-base selection (`car` vs `car-no-highways`), and all negative guards.
#[test]
fn zero_touch_overlay_and_penalty_certification_parity() {
    use sidewinder_core::car::{CAR_ENDS_ONLY, CAR_FERRY, CAR_TOLL, CarWay};
    use sidewinder_core::cost::Overlay;
    use sidewinder_core::hierarchy::{self, customize::TopologyPrep, turn_table::TtFormat};
    use sidewinder_core::kinds::QUIET;
    use sidewinder_core::plan::Planner;
    use sidewinder_core::preferences::{Modifiers, Preferences, finish, start};
    use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay, View};
    use sidewinder_core::snap::Snapper;
    use sidewinder_core::via_bans;

    // 4×4 grid (nodes 0..16) plus an isolated island (nodes 16, 17), a private
    // car driveway enclave (node 18 off node 0), and a private bike spur (node 19 off node 15).
    let mut nodes = Vec::new();
    for y in 0..4i32 {
        for x in 0..4i32 {
            nodes.push([-900_000_000 + x * 6000, 380_000_000 + y * 6000]);
        }
    }
    nodes.push([-899_900_000, 380_000_000]); // 16 (isolated island)
    nodes.push([-899_894_000, 380_000_000]); // 17 (isolated island)
    nodes.push([-900_006_000, 380_000_000]); // 18 (car enclave driveway off node 0)
    nodes.push([-899_976_000, 380_018_000]); // 19 (bike private spur off node 15)
    // Add a 210-edge residential tail off node 3 so `Snapper` keeps the main component (>= MIN_NETWORK_EDGES).
    let tail_start = nodes.len() as u32;
    for k in 0..210i32 {
        nodes.push([-899_982_000 + (k + 1) * 500, 380_000_000]);
    }

    let mut net = Network::new(&nodes);
    let mut edge_ids: Vec<(u32, u32)> = Vec::new();
    let mut add_edge = |net: &mut Network, a: u32, b: u32, rc: RoadClass, lv: u8, area: u8| -> u32 {
        let id = edge_ids.len() as u32;
        let s = net.edge(a, b);
        s.way.road_class = rc as u8;
        s.way.level = lv;
        s.area = area;
        edge_ids.push((a, b));
        id
    };

    // Row 0 (bottom): residential quiet route 0-1-2-3.
    let e_r0_0 = add_edge(&mut net, 0, 1, RoadClass::Residential, QUIET, 0);
    let e_r0_1 = add_edge(&mut net, 1, 2, RoadClass::Residential, QUIET, 0);
    let e_r0_2 = add_edge(&mut net, 2, 3, RoadClass::Residential, QUIET, 0);
    // Row 1: fast motorway corridor 4-5-6-7 (middle edge e_mw_toll has CAR_TOLL).
    let e_mw_0 = add_edge(&mut net, 4, 5, RoadClass::Motorway, BUSY, 0);
    let e_mw_toll = add_edge(&mut net, 5, 6, RoadClass::Motorway, BUSY, 0);
    let e_mw_2 = add_edge(&mut net, 6, 7, RoadClass::Motorway, BUSY, 0);
    // Row 2: secondary corridor 8-9-10-11 (middle edge e_sec_ferry has CAR_FERRY).
    let e_sec_0 = add_edge(&mut net, 8, 9, RoadClass::Secondary, BUSY, 0);
    let e_sec_ferry = add_edge(&mut net, 9, 10, RoadClass::Secondary, BUSY, 0);
    let e_sec_2 = add_edge(&mut net, 10, 11, RoadClass::Secondary, BUSY, 0);
    // Row 3 (top): park residential corridor 12-13-14-15.
    let e_park_0 = add_edge(&mut net, 12, 13, RoadClass::Residential, QUIET, graph::AREA_PARK);
    let e_park_1 = add_edge(&mut net, 13, 14, RoadClass::Residential, QUIET, graph::AREA_PARK);
    let e_park_2 = add_edge(&mut net, 14, 15, RoadClass::Residential, QUIET, graph::AREA_PARK);
    // Vertical links connecting rows.
    for x in 0..4u32 {
        for y in 0..3u32 {
            let rc = if x == 0 || x == 3 { RoadClass::Residential } else { RoadClass::Tertiary };
            add_edge(&mut net, y * 4 + x, (y + 1) * 4 + x, rc, QUIET, 0);
        }
    }
    let e_island = add_edge(&mut net, 16, 17, RoadClass::Residential, QUIET, 0);
    let e_car_priv = add_edge(&mut net, 18, 0, RoadClass::Service, QUIET, 0);
    add_edge(&mut net, 3, tail_start, RoadClass::Residential, QUIET, 0);
    for k in 0..209u32 {
        add_edge(&mut net, tail_start + k, tail_start + k + 1, RoadClass::Residential, QUIET, 0);
    }
    let e_bike_priv = edge_ids.len() as u32;
    {
        let s = net.edge(15, 19);
        s.way.road_class = RoadClass::Residential as u8;
        s.way.level = QUIET;
        s.way.flags = 0;
        s.way.foot = 0;
        edge_ids.push((15, 19));
    }

    let mut g = net.build();
    let n_ways = g.n_ways();
    let mut car_ways = vec![
        CarWay {
            fwd: 45,
            bwd: 45,
            flags: 0,
            _pad: 0,
        };
        n_ways
    ];
    // Motorway edges: fast 110 km/h; middle one is a toll road.
    for e in [e_mw_0, e_mw_toll, e_mw_2] {
        let w = g.edge_way(e as usize) as usize;
        car_ways[w] = CarWay {
            fwd: 110,
            bwd: 110,
            flags: if e == e_mw_toll { CAR_TOLL } else { 0 },
            _pad: 0,
        };
    }
    // Ferry edge on row 2.
    let w_ferry = g.edge_way(e_sec_ferry as usize) as usize;
    car_ways[w_ferry] = CarWay {
        fwd: 80,
        bwd: 80,
        flags: CAR_FERRY,
        _pad: 0,
    };
    // Car private driveway enclave (single boundary junction 0 -> shortcut-free!).
    let w_car_priv = g.edge_way(e_car_priv as usize) as usize;
    car_ways[w_car_priv] = CarWay {
        fwd: 20,
        bwd: 20,
        flags: CAR_ENDS_ONLY,
        _pad: 0,
    };
    g.car_ways = keep(car_ways);
    g.car_ends = keep(vec![[e_car_priv, 1]]);
    g.car_roads = true;

    // Bike private end on e_bike_priv.
    let w_bike_priv = g.edge_way(e_bike_priv as usize);
    g.rider_ways = keep(vec![RiderWay {
        way: w_bike_priv,
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD,
        foot: 0,
        foot_priority: 0,
        flags3: 0,
        _pad: [0; 3],
    }]);
    g.bike_ends = keep(vec![[e_bike_priv, 1]]);
    let mut rbits = vec![0u32; g.n_edges().div_ceil(32) + 1];
    rbits[(e_bike_priv as usize) / 32] |= 1u32 << ((e_bike_priv as usize) % 32);
    g.rider_end_bits = keep(rbits);

    // Add a bike multi-edge via-way ban along row 0 forward (0->1->2->3).
    let ban_seq = vec![e_r0_0 * 2, e_r0_1 * 2, e_r0_2 * 2];
    let expanded = via_bans::expand(&[ban_seq], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut nflags = g.node_flags.to_vec();
    for &v in &expanded.junctions {
        nflags[v as usize] |= u32::from(sidewinder_core::kinds::N_VIA_BAN);
    }
    g.node_flags = keep(nflags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);
    g.graph_id = graph::compute_graph_id(&g);

    let apply_pref = |mode: &str, profile: &str, prefs: &str, mods: Modifiers| {
        let (m, s, base) = start(mode, Some(profile)).unwrap();
        let pm = sidewinder_core::preferences::Mode::from_name(m).unwrap();
        let p = Preferences::parse(pm, prefs).unwrap();
        finish(m, s, &base, p, mods).unwrap().params
    };

    let p_safer = Params::builtin("safer", None).unwrap();
    let p_direct = Params::builtin("direct", None).unwrap();
    let p_car = Params::builtin("car", None).unwrap();
    let p_car_no_hw = Params::builtin("car-no-highways", None).unwrap();
    let mut p_walk_direct = Params::builtin("walk-direct", None).unwrap();
    p_walk_direct.sides = false;

    for (fmt_label, format) in [("v1", TtFormat::V1), ("v2", TtFormat::V2 { hot_min: 4 })] {
        let dir = scratch_dir(&format!("zero-touch-{fmt_label}"));
        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let hier_path = dir.join("zt.swmap.hier");
        h.write(&hier_path, &serde_json::json!({ "graph": hierarchy::stamp_of(&g) })).unwrap();
        let down = h.down();
        let id = h.id();
        let prep = TopologyPrep::new(&h);
        for (name, p) in [("safer", &p_safer), ("direct", &p_direct), ("car", &p_car), ("walk-direct", &p_walk_direct)] {
            let wp = weights::Profile::of(&g, name, p);
            let wc = weights::customize(&g, &h, &down, &wp);
            weights::write(&weights::path_for(&hier_path, &wp), &g, &id, &wp, &wc, &serde_json::json!({})).unwrap();
            let tp = turn_table::Profile::of(&g, name, p).unwrap();
            turn_table::customize_to_file_with_prep_format(
                &turn_table::path_for(&hier_path, &tp),
                &g,
                &h,
                &id,
                &tp,
                true,
                format.clone(),
                &prep,
                &serde_json::json!({}),
                Some(&dir),
                &|| false,
            )
            .unwrap()
            .unwrap();
        }
        let pool = Arc::new(Pool::load(&hier_path, &g).unwrap());

        let make_metric = |p: &Params| {
            let tt = pool.turn_table_for(&g, p);
            let cert = if tt.is_none() { pool.certifying_turn_table_for(&g, p) } else { None };
            Metric::lazy(&g, p.clone())
                .with_potential(pool.potential_for(&g, p))
                .with_turn_table(tt)
                .with_certifying_turn_table(cert)
        };

        let assert_parity = |label: &str, m: &Metric, sa: &sidewinder_core::search::Snap, sb: &sidewinder_core::search::Snap, want_outcome: Outcome| {
            let mut s_ref = Search::new(&g);
            s_ref.disable_turn_tables = true;
            let want = s_ref.route(&g, m, sa, sb);
            let mut s_tt = Search::new(&g);
            let got = s_tt.route(&g, m, sa, sb);
            assert_eq!(s_tt.last_turn_table, want_outcome, "{fmt_label}/{label}: outcome mismatch");
            match (want, got) {
                (None, None) => {}
                (Some(w), Some(r)) => {
                    close(f64::from(r.weight), f64::from(w.weight), &format!("{fmt_label}/{label}"));
                    if want_outcome == Outcome::Used {
                        assert_eq!(r.weight.to_bits(), w.weight.to_bits(), "{fmt_label}/{label}: weight bit-parity");
                    }
                }
                (w, r) => panic!("{fmt_label}/{label}: reachability mismatch: want={} got={}", w.is_some(), r.is_some()),
            }
        };

        // 1. car + avoidTolls: toll-free (row 0) certifies Used; toll-touching (row 1) falls back & matches A*.
        let p_car_tolls = apply_pref(
            "car",
            "fastest",
            "{}",
            Modifiers {
                avoid_tolls: true,
                ..Default::default()
            },
        );
        let m_car_tolls = make_metric(&p_car_tolls);
        assert!(m_car_tolls.turn_table.is_none() && m_car_tolls.certifying_turn_table.is_some());
        assert_parity(
            "car+avoidTolls unaffected",
            &m_car_tolls,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car+avoidTolls toll-touching",
            &m_car_tolls,
            &at(&g, e_mw_0, 0.2),
            &at(&g, e_mw_2, 0.8),
            Outcome::Ineligible,
        );

        // 2. car + avoidFerries: ferry-free certifies Used; ferry-touching falls back & matches A*.
        let p_car_ferries = apply_pref(
            "car",
            "fastest",
            "{}",
            Modifiers {
                avoid_ferries: true,
                ..Default::default()
            },
        );
        let m_car_ferries = make_metric(&p_car_ferries);
        assert_parity(
            "car+avoidFerries unaffected",
            &m_car_ferries,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_2, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car+avoidFerries ferry-touching",
            &m_car_ferries,
            &at(&g, e_sec_0, 0.2),
            &at(&g, e_sec_2, 0.8),
            Outcome::Ineligible,
        );

        // 3. car + motorways: 0.25 and car-no-highways over car TT.
        let p_car_mw_low = apply_pref("car", "fastest", r#"{"motorways": 0.25}"#, Modifiers::default());
        let m_car_mw_low = make_metric(&p_car_mw_low);
        assert_parity(
            "car+motorways:0.25 unaffected",
            &m_car_mw_low,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car+motorways:0.25 motorway-touching",
            &m_car_mw_low,
            &at(&g, e_mw_0, 0.2),
            &at(&g, e_mw_2, 0.8),
            Outcome::Ineligible,
        );
        let m_car_no_hw = make_metric(&p_car_no_hw);
        assert_parity(
            "car-no-highways unaffected",
            &m_car_no_hw,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car-no-highways motorway-touching",
            &m_car_no_hw,
            &at(&g, e_mw_0, 0.2),
            &at(&g, e_mw_2, 0.8),
            Outcome::Ineligible,
        );

        // 4. Overlays (soft AND hard) on safer, direct, car: off-route -> Used; on-route -> Ineligible fallback.
        for (name, p) in [("safer", &p_safer), ("direct", &p_direct), ("car", &p_car)] {
            let m = make_metric(p);
            let off_soft = m.with_overlay(Arc::new(Overlay::new(vec![(e_park_1, 500.0)])));
            let off_hard = m.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_park_1])));
            let on_soft = m.with_overlay(Arc::new(Overlay::new(vec![(e_r0_1, 500.0)])));
            let on_hard = m.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_r0_1])));
            assert_parity(
                &format!("{name} soft avoid off-route"),
                &off_soft,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_1, 0.8),
                Outcome::Used,
            );
            assert_parity(
                &format!("{name} hard avoid off-route"),
                &off_hard,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_1, 0.8),
                Outcome::Used,
            );
            assert_parity(
                &format!("{name} soft avoid on-route"),
                &on_soft,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_1, 0.8),
                Outcome::Ineligible,
            );
            assert_parity(
                &format!("{name} hard avoid on-route"),
                &on_hard,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_1, 0.8),
                Outcome::Ineligible,
            );
            // Same-edge with off-route vs on-route soft/hard overlay.
            assert_parity(
                &format!("{name} same-edge off-route"),
                &off_hard,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_0, 0.8),
                Outcome::Used,
            );
            let same_soft = m.with_overlay(Arc::new(Overlay::new(vec![(e_r0_0, 50.0)])));
            let same_hard = m.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_r0_0])));
            assert_parity(
                &format!("{name} same-edge soft"),
                &same_soft,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_0, 0.8),
                Outcome::Ineligible,
            );
            assert_parity(
                &format!("{name} same-edge hard"),
                &same_hard,
                &at(&g, e_r0_0, 0.2),
                &at(&g, e_r0_0, 0.8),
                Outcome::Ineligible,
            );
            // Hard-blocked snap edge via Snapper: Snapper skips blocked e_r0_0, routes from snapped neighbor, certifies Used!
            let snapper = Snapper::new(&g);
            let pt_a = at(&g, e_r0_0, 0.5).point;
            let pt_b = at(&g, e_park_2, 0.5).point;
            let sa = snapper.snap(&g, &same_hard, pt_a, 1000.0).unwrap();
            let sb = snapper.snap(&g, &same_hard, pt_b, 1000.0).unwrap();
            assert_ne!(sa.edge, e_r0_0, "Snapper must skip hard-blocked edge");
            assert_parity(&format!("{name} snapped around hard-blocked edge"), &same_hard, &sa, &sb, Outcome::Used);
        }

        // 5. safer + newRider, safer + parks: 0.5, direct + parks: 0.5, safer + turns: 0.5 (`turns_identical == false`).
        let p_new_rider = apply_pref(
            "bike",
            "safer",
            "{}",
            Modifiers {
                new_rider: true,
                ..Default::default()
            },
        );
        let m_new_rider = make_metric(&p_new_rider);
        assert_parity(
            "safer+newRider unaffected",
            &m_new_rider,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "safer+newRider secondary-touching",
            &m_new_rider,
            &at(&g, e_sec_0, 0.2),
            &at(&g, e_sec_2, 0.8),
            Outcome::Ineligible,
        );

        for (label, p) in [
            ("safer+parks:0.5", apply_pref("bike", "safer", r#"{"parks": 0.5}"#, Modifiers::default())),
            ("direct+parks:0.5", apply_pref("bike", "direct", r#"{"parks": 0.5}"#, Modifiers::default())),
        ] {
            let m = make_metric(&p);
            assert_parity(&format!("{label} park-free"), &m, &at(&g, e_r0_0, 0.2), &at(&g, e_r0_1, 0.8), Outcome::Used);
            assert_parity(
                &format!("{label} park-touching"),
                &m,
                &at(&g, e_park_0, 0.2),
                &at(&g, e_park_2, 0.8),
                Outcome::Ineligible,
            );
        }

        let p_safer_turns = apply_pref("bike", "safer", r#"{"turns": 0.5}"#, Modifiers::default());
        let m_safer_turns = make_metric(&p_safer_turns);
        // Straight along row 0 has 0° angle turns -> unaffected! Turning onto vertical leg has 90° turn -> fallback!
        assert_parity(
            "safer+turns:0.5 straight",
            &m_safer_turns,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "safer+turns:0.5 with 90deg turn",
            &m_safer_turns,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_park_0, 0.8),
            Outcome::Ineligible,
        );

        // 6. Combined certifying TT + overlay (`car + avoidTolls + avoid polygon`).
        let m_car_tolls_off = m_car_tolls.with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_park_1])));
        let m_car_tolls_on = m_car_tolls.with_overlay(Arc::new(Overlay::new(vec![(e_r0_1, 500.0)])));
        assert_parity(
            "car+avoidTolls+off-route avoid",
            &m_car_tolls_off,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car+avoidTolls+on-route avoid",
            &m_car_tolls_on,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_1, 0.8),
            Outcome::Ineligible,
        );

        // 7. Car enclave + avoidTolls & off-route / on-route overlay.
        assert_parity(
            "car enclave+avoidTolls unaffected",
            &m_car_tolls,
            &at(&g, e_car_priv, 0.5),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        let m_car_enc_off = make_metric(&p_car).with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_park_1])));
        let m_car_enc_on = make_metric(&p_car).with_overlay(Arc::new(Overlay::new(vec![(e_car_priv, 100.0)])));
        assert_parity(
            "car enclave+off-route avoid",
            &m_car_enc_off,
            &at(&g, e_car_priv, 0.5),
            &at(&g, e_r0_1, 0.8),
            Outcome::Used,
        );
        assert_parity(
            "car enclave+on-enclave avoid",
            &m_car_enc_on,
            &at(&g, e_car_priv, 0.5),
            &at(&g, e_r0_1, 0.8),
            Outcome::Ineligible,
        );

        // 8. Via-ban fallback on certifying TT and overlaid TT (row 0 forward 0->1->2->3 is via-banned!).
        assert_parity(
            "safer+newRider via-ban fallback",
            &m_new_rider,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_2, 0.8),
            Outcome::ViaBanFallback,
        );
        let m_safer_off = make_metric(&p_safer).with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![e_park_1])));
        assert_parity(
            "safer+overlay via-ban fallback",
            &m_safer_off,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_r0_2, 0.8),
            Outcome::ViaBanFallback,
        );

        // 9. Unreachable route (`NoRoute` from base TT certifies `None` immediately with `Outcome::Used`).
        assert_parity(
            "car+avoidTolls unreachable",
            &m_car_tolls,
            &at(&g, e_r0_0, 0.5),
            &at(&g, e_island, 0.5),
            Outcome::Used,
        );
        assert_parity(
            "safer+overlay unreachable",
            &m_safer_off,
            &at(&g, e_r0_0, 0.5),
            &at(&g, e_island, 0.5),
            Outcome::Used,
        );

        // 10. Negative tests: ZERO false certification!
        let neg_models: Vec<(&str, Params)> = vec![
            ("safer+parks:2", apply_pref("bike", "safer", r#"{"parks": 2}"#, Modifiers::default())),
            ("safer+busy:2", apply_pref("bike", "safer", r#"{"busy": 2}"#, Modifiers::default())),
            ("safer+detour:0.5", apply_pref("bike", "safer", r#"{"detour": 0.5}"#, Modifiers::default())),
            ("safer+hills:avoid", apply_pref("bike", "safer", r#"{"hills": 0.2}"#, Modifiers::default())),
            (
                "safer+cargo",
                apply_pref(
                    "bike",
                    "safer",
                    "{}",
                    Modifiers {
                        cargo: true,
                        ..Default::default()
                    },
                ),
            ),
            ("scofflaw", Params::builtin("scofflaw", None).unwrap()),
            ("walk-direct sided", Params::builtin("walk-direct", None).unwrap()),
            ("car-fewer-turns", Params::builtin("car-fewer-turns", None).unwrap()),
            ("car+motorways:2", apply_pref("car", "fastest", r#"{"motorways": 2}"#, Modifiers::default())),
        ];
        for (label, p) in neg_models {
            assert!(pool.certifying_turn_table_for(&g, &p).is_none(), "{fmt_label}/{label}: must NOT certify");
            let m = make_metric(&p);
            assert!(m.turn_table.is_none() && m.certifying_turn_table.is_none(), "{fmt_label}/{label}");
            assert_parity(label, &m, &at(&g, e_r0_0, 0.2), &at(&g, e_r0_1, 0.8), Outcome::Ineligible);
        }

        // Private rider_ends view opening area 1 must NEVER use TT (neither exact nor certifying).
        let m_safer_exact = make_metric(&p_safer);
        let view = View::for_leg(&m_safer_exact, e_r0_0, e_bike_priv).expect("opens private bike area 1");
        let m_nr_priv = m_new_rider.with_rider_view(view);
        assert_parity(
            "safer+newRider private rider_ends",
            &m_nr_priv,
            &at(&g, e_r0_0, 0.2),
            &at(&g, e_bike_priv, 0.5),
            Outcome::Ineligible,
        );

        // 11. `Planner::plan_capped` with overlay and certifying TT matches A*.
        let snapper = Snapper::new(&g);
        let a_pt = at(&g, e_r0_0, 0.2).point;
        let b_pt = at(&g, e_r0_1, 0.8).point;
        for (label, m) in [("safer+off-avoid", &m_safer_off), ("safer+newRider", &m_new_rider)] {
            let mut pl_ref = Planner::new(&g, m, &snapper).with_hierarchy(Some(Arc::clone(&pool)));
            pl_ref.search.disable_turn_tables = true;
            let r_ref = pl_ref.plan_capped(a_pt, b_pt).unwrap();
            let mut pl_tt = Planner::new(&g, m, &snapper).with_hierarchy(Some(Arc::clone(&pool)));
            let r_tt = pl_tt.plan_capped(a_pt, b_pt).unwrap();
            assert_eq!(pl_tt.search.last_turn_table, Outcome::Used, "{fmt_label}/planner/{label}");
            close(r_tt.distance, r_ref.distance, &format!("{fmt_label}/planner/{label}/dist"));
            close(r_tt.time, r_ref.time, &format!("{fmt_label}/planner/{label}/time"));
        }

        // 12. Pool tie-breaking: adding `car-no-highways` `.tt` causes `car-no-highways + avoidTolls`
        //     to select `car-no-highways` over `car`, certifying highway-using toll-free trips!
        let tp_no_hw = turn_table::Profile::of(&g, "car-no-highways", &p_car_no_hw).unwrap();
        turn_table::customize_to_file_with_prep_format(
            &turn_table::path_for(&hier_path, &tp_no_hw),
            &g,
            &h,
            &id,
            &tp_no_hw,
            true,
            format,
            &prep,
            &serde_json::json!({}),
            Some(&dir),
            &|| false,
        )
        .unwrap()
        .unwrap();
        let pool2 = Pool::load(&hier_path, &g).unwrap();
        let p_no_hw_tolls = apply_pref(
            "car",
            "no-highways",
            "{}",
            Modifiers {
                avoid_tolls: true,
                ..Default::default()
            },
        );
        let (picked_tt, picked_base) = pool2.certifying_turn_table_for(&g, &p_no_hw_tolls).unwrap();
        assert_eq!(
            picked_base.car_motorway_extra, p_car_no_hw.car_motorway_extra,
            "{fmt_label}: must select tighter car-no-highways base over car"
        );
        let m_no_hw_tolls = Metric::lazy(&g, p_no_hw_tolls).with_certifying_turn_table(Some((picked_tt, picked_base)));
        // Non-toll motorway leg (e_mw_0 -> e_mw_0) certifies Used under car-no-highways base!
        assert_parity(
            "car-no-highways+avoidTolls motorway-free-of-toll",
            &m_no_hw_tolls,
            &at(&g, e_mw_0, 0.2),
            &at(&g, e_mw_0, 0.8),
            Outcome::Used,
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Ignored Missouri v5 benchmark & 100% route-cost parity check for
/// zero-touch TT2 certification on `bench/trips-missouri.json`.
///
/// Run with:
/// `SIDEWINDER_BENCH_GRAPH=/path/to/mo.swmap SIDEWINDER_BENCH_TRIPS=bench/trips-missouri.json cargo test --release -p sidewinder-core --test integration missouri_v5_zero_touch_bench_and_parity -- --ignored --nocapture`
#[test]
#[ignore]
fn missouri_v5_zero_touch_bench_and_parity() {
    use sidewinder_core::cost::Overlay;
    use sidewinder_core::preferences::{Modifiers, Preferences, finish, start};
    use sidewinder_core::snap::Snapper;
    use std::time::Instant;

    let graph_path = PathBuf::from(std::env::var("SIDEWINDER_BENCH_GRAPH").expect("set SIDEWINDER_BENCH_GRAPH"));
    let trips_path = std::env::var("SIDEWINDER_BENCH_TRIPS").map(PathBuf::from).unwrap_or_else(|_| {
        let local = PathBuf::from("bench/trips-missouri.json");
        if local.exists() {
            local
        } else {
            PathBuf::from("../../bench/trips-missouri.json")
        }
    });
    let hier_path = sidewinder_core::hierarchy::path_for(&graph_path);

    let g = graph::load(&graph_path).expect("load graph");
    let pool = Arc::new(Pool::load(&hier_path, &g).expect("load hierarchy pool"));
    let snapper = Snapper::new(&g);
    eprintln!(
        "Loaded graph ({} edges), pool profiles={:?}, turn_tables={:?}",
        g.n_edges(),
        pool.names(),
        pool.turn_table_names()
    );

    let raw: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&trips_path).expect("read trips")).unwrap();
    let trips: Vec<(String, [f64; 2], [f64; 2])> = raw
        .into_iter()
        .map(|(name, v)| {
            let pts: Vec<[f64; 2]> = serde_json::from_value(v).unwrap();
            (name, pts[0], pts[pts.len() - 1])
        })
        .collect();

    let apply_pref = |mode: &str, profile: &str, prefs: &str, mods: Modifiers| {
        let (m, s, base) = start(mode, Some(profile)).unwrap();
        let pm = sidewinder_core::preferences::Mode::from_name(m).unwrap();
        let p = Preferences::parse(pm, prefs).unwrap();
        finish(m, s, &base, p, mods).unwrap().params
    };

    let build_metric = |p: &Params| {
        let tt = pool.turn_table_for(&g, p);
        let cert = if tt.is_none() { pool.certifying_turn_table_for(&g, p) } else { None };
        Metric::lazy(&g, p.clone())
            .with_potentials(pool.potentials_for(&g, p))
            .with_turn_table(tt)
            .with_certifying_turn_table(cert)
            .with_dist_potential(pool.distance_for(p))
    };

    // Build an off-route overlay (edges near an isolated corner of Missouri far from all 26 trips:
    // northwest corner near [-95.5, 40.5]) and an on-route overlay (middle edges of each safer trip).
    let off_edges: Vec<(u32, f32)> = (0..g.n_edges() as u32)
        .filter(|&e| {
            let c = g.coord(g.edge_from(e as usize));
            c[0] < -95.2 && c[1] > 40.3
        })
        .take(25)
        .map(|e| (e, 600.0))
        .collect();
    assert!(!off_edges.is_empty(), "need off-route edges");
    let off_overlay = Arc::new(Overlay::new(off_edges));

    // Collect one interior edge from every baseline safer trip so on-route avoid hits 100% of trips.
    let p_safer = Params::builtin("safer", None).unwrap();
    let p_direct = Params::builtin("direct", None).unwrap();
    let p_car = Params::builtin("car", None).unwrap();
    let m_safer_base = build_metric(&p_safer);
    let mut on_edges = Vec::new();
    {
        let mut s = Search::new(&g);
        for (_, a, b) in &trips {
            let sa = snapper.snap(&g, &m_safer_base, *a, 500.0).unwrap();
            let sb = snapper.snap(&g, &m_safer_base, *b, 500.0).unwrap();
            if let Some(f) = s.route(&g, &m_safer_base, &sa, &sb)
                && f.des.len() >= 3
            {
                on_edges.push((f.des[f.des.len() / 2] >> 1, 600.0));
            }
        }
    }
    let on_overlay = Arc::new(Overlay::new(on_edges));

    let scenarios: Vec<(&str, Metric<'_>)> = vec![
        (
            "car + avoidTolls",
            build_metric(&apply_pref(
                "car",
                "fastest",
                "{}",
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )),
        ),
        (
            "car + avoidFerries",
            build_metric(&apply_pref(
                "car",
                "fastest",
                "{}",
                Modifiers {
                    avoid_ferries: true,
                    ..Default::default()
                },
            )),
        ),
        ("safer + off-route avoid", build_metric(&p_safer).with_overlay(Arc::clone(&off_overlay))),
        ("direct + off-route avoid", build_metric(&p_direct).with_overlay(Arc::clone(&off_overlay))),
        ("car + off-route avoid", build_metric(&p_car).with_overlay(Arc::clone(&off_overlay))),
        ("safer + on-route avoid", build_metric(&p_safer).with_overlay(Arc::clone(&on_overlay))),
        (
            "direct + parks: 0.5",
            build_metric(&apply_pref("bike", "direct", r#"{"parks": 0.5}"#, Modifiers::default())),
        ),
        (
            "safer + newRider",
            build_metric(&apply_pref(
                "bike",
                "safer",
                "{}",
                Modifiers {
                    new_rider: true,
                    ..Default::default()
                },
            )),
        ),
        ("car-no-highways", build_metric(&Params::builtin("car-no-highways", None).unwrap())),
    ];

    eprintln!(
        "\n{:<26} | {:>7} | {:>9} | {:>9} | {:>9} | {:>9} | {:>9} | {:>9} | {:>9} | {:>6}",
        "Scenario", "TT Hits", "A* med", "TT med", "A* mean", "TT mean", "A* max", "TT max", "FB ovhd", "Parity"
    );
    eprintln!("{}", "-".repeat(126));

    let mut s_astar = Search::new(&g);
    s_astar.disable_turn_tables = true;
    let mut s_tt = Search::new(&g);

    for (label, m) in &scenarios {
        // Pre-snap once (same snaps for A* and TT, matching Search::route).
        let snapped: Vec<_> = trips
            .iter()
            .map(|(name, a, b)| {
                let sa = snapper.snap(&g, m, *a, 500.0).unwrap();
                let sb = snapper.snap(&g, m, *b, 500.0).unwrap();
                (name.as_str(), sa, sb)
            })
            .collect();

        // Warm caches once before timing.
        for (_, sa, sb) in &snapped {
            let _ = s_astar.route(&g, m, sa, sb);
            let _ = s_tt.route(&g, m, sa, sb);
        }

        let mut astar_ms = Vec::with_capacity(snapped.len());
        let mut tt_ms = Vec::with_capacity(snapped.len());
        let mut fb_overhead_ms = Vec::new();
        let mut hits = 0usize;
        let mut parity_ok = 0usize;

        for (name, sa, sb) in &snapped {
            let mut ta = [0.0f64; 5];
            let mut tt_t = [0.0f64; 5];
            let mut ref_w = None;
            let mut got_w = None;
            let mut last_out = Outcome::Ineligible;

            for rep in 0..5 {
                if rep % 2 == 0 {
                    let t0 = Instant::now();
                    let ra = s_astar.route(&g, m, sa, sb);
                    ta[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                    ref_w = ra.map(|f| f.weight);

                    let t1 = Instant::now();
                    let rt = s_tt.route(&g, m, sa, sb);
                    tt_t[rep] = t1.elapsed().as_secs_f64() * 1000.0;
                    got_w = rt.map(|f| f.weight);
                    last_out = s_tt.last_turn_table;
                } else {
                    let t1 = Instant::now();
                    let rt = s_tt.route(&g, m, sa, sb);
                    tt_t[rep] = t1.elapsed().as_secs_f64() * 1000.0;
                    got_w = rt.map(|f| f.weight);
                    last_out = s_tt.last_turn_table;

                    let t0 = Instant::now();
                    let ra = s_astar.route(&g, m, sa, sb);
                    ta[rep] = t0.elapsed().as_secs_f64() * 1000.0;
                    ref_w = ra.map(|f| f.weight);
                }
            }
            ta.sort_by(f64::total_cmp);
            tt_t.sort_by(f64::total_cmp);
            astar_ms.push(ta[2]);
            tt_ms.push(tt_t[2]);

            if last_out == Outcome::Used {
                hits += 1;
            } else {
                fb_overhead_ms.push(tt_t[2] - ta[2]);
            }

            match (ref_w, got_w) {
                (Some(w_ref), Some(w_got)) => {
                    let tol = f64::from(w_ref.abs()) * 1e-4 + 1e-3;
                    assert!(
                        (f64::from(w_got) - f64::from(w_ref)).abs() <= tol,
                        "{label} trip {name}: cost mismatch got={w_got} ref={w_ref} (outcome={last_out:?})"
                    );
                    if last_out == Outcome::Used {
                        assert_eq!(w_got.to_bits(), w_ref.to_bits(), "{label} trip {name}: TT Used must match bit-exact");
                    }
                    parity_ok += 1;
                }
                (None, None) => parity_ok += 1,
                _ => panic!("{label} trip {name}: reachability mismatch ref={ref_w:?} got={got_w:?}"),
            }
        }

        astar_ms.sort_by(f64::total_cmp);
        tt_ms.sort_by(f64::total_cmp);
        fb_overhead_ms.sort_by(f64::total_cmp);
        let med = |v: &[f64]| {
            let n = v.len();
            if n % 2 == 1 { v[n / 2] } else { 0.5 * (v[n / 2 - 1] + v[n / 2]) }
        };
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
        let max = |v: &[f64]| v.last().copied().unwrap_or(0.0);
        let fb_str = if fb_overhead_ms.is_empty() {
            "n/a".to_string()
        } else {
            format!("{:+.2}ms", med(&fb_overhead_ms))
        };
        eprintln!(
            "{:<26} | {:>3}/{:<3} | {:>7.2}ms | {:>7.2}ms | {:>7.2}ms | {:>7.2}ms | {:>7.2}ms | {:>7.2}ms | {:>9} | {:>2}/{:<2}",
            label,
            hits,
            snapped.len(),
            med(&astar_ms),
            med(&tt_ms),
            mean(&astar_ms),
            mean(&tt_ms),
            max(&astar_ms),
            max(&tt_ms),
            fb_str,
            parity_ok,
            snapped.len(),
        );
    }
}
