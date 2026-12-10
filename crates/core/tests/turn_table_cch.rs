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
    assert!(
        !tt_safer.up_wide.is_empty() || !tt_safer.down_wide.is_empty(),
        "20-spoke hub should exercise WIDE_PORT escapes"
    );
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
        assert!(!tt.loop_nodes.is_empty(), "expected lower-loop overrides for P-turn/self-loop");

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
