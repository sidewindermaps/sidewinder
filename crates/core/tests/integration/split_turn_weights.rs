//! End-to-end admissibility, parity, car `least_turn`, and settle-reduction
//! tests for pure-`.w` split-turn residual (`a + b`) `SWWGHT04` weights.
use serde_json::json;
use sidewinder_core::{
    car::{self, CAR_ENDS_BWD, CAR_ENDS_FWD, CAR_ENDS_ONLY, CAR_FERRY, CAR_TOLL, CarWay},
    cost::{self, Metric, Overlay, Params},
    graph::{self, Graph},
    hierarchy::{self, Junctions, OrderParams, Pool, customize, weights},
    kinds::{BUSY, MODERATE, N_BLOCKS_CAR, N_CAR_BAN, N_GIVE_WAY, N_PRIVATE_BIKE, N_SIGNALS, N_STOP, N_STOP_ALL, N_TURN_BAN, N_VIA_BAN, QUIET, RoadClass},
    preferences::{self, Modifiers},
    rider_ends::{RIDER_BIKE, RiderWay, View},
    search::{Search, Snap, Tree, potential::Query},
    test_support::{Network, at, close},
    via_bans,
};
use std::path::Path;
use std::sync::Arc;

struct Rng(u32);
impl Rng {
    fn next(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % n
    }
}

fn unguided_dijkstra(search: &mut Search, g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> Option<f32> {
    let mut plain = m.clone();
    plain.potential = None;
    plain.secondary_potential = None;
    plain.turn_table = None;
    plain.dist_potential = None;
    plain.min_per_m = 0.0;
    search.route(g, &plain, src, dst).map(|f| f.weight)
}

/// Exact minimum remaining cost to `dst` after arriving at `head(de)` along
/// each directed edge `de`, respecting `car::Ends` when `m.is_car()`.
fn exact_remaining_from_dirs(g: &Graph, m: &Metric, dst: &Snap, car_ends: Option<&car::Ends>) -> Vec<f64> {
    let n = g.n_edges() * 2;
    let usable = |de: u32| m.usable(de) && car_ends.is_none_or(|e| e.admits(g, de));
    let mut rem = vec![f64::INFINITY; n];
    let mut arcs = Vec::new();
    for de in 0..n as u32 {
        if !usable(de) {
            continue;
        }
        for &next in g.out_arcs(g.head(de)) {
            if !usable(next) {
                continue;
            }
            let turn = f64::from(m.turn(de, next));
            let cost = f64::from(m.weight(next));
            if !turn.is_finite() || !cost.is_finite() {
                continue;
            }
            if next / 2 == dst.edge {
                let share = if next % 2 == 0 { dst.frac } else { 1.0 - dst.frac };
                rem[de as usize] = rem[de as usize].min(turn + cost * share);
            }
            arcs.push((de as usize, next as usize, turn + cost));
        }
    }
    for _ in 0..n {
        let mut changed = false;
        for &(a, b, w) in &arcs {
            let cand = w + rem[b];
            if cand < rem[a] {
                rem[a] = cand;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    rem
}

fn write_pool_variant(g: &Graph, dir: &Path, entries: &[(&str, Params)], legacy: bool) -> Pool {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let j = Junctions::of(g);
    let ord = hierarchy::junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
    let h = hierarchy::junction_hierarchy(&j, &ord).unwrap();
    let hier = dir.join("net.swmap.hier");
    h.write(&hier, &json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for (name, p) in entries {
        let mut prof = weights::Profile::of(g, name, p);
        if legacy {
            prof.turn_split = false;
            if prof.params.is_car() {
                prof.least_turn = false;
                prof.car_knobs = None;
            }
        }
        let c = weights::customize(g, &h, &down, &prof);
        weights::write(&weights::path_for(&hier, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    Pool::load(&hier, g).unwrap()
}

/// Builds a rich bike network with busy/moderate/quiet roads, signals, stops,
/// one-way streets, private streets & private gate (`rider_ends`), turn bans,
/// bike via-way bans, and optional left-hand traffic.
fn rich_bike_network(seed: u32, side: u32, left_hand: bool) -> Graph {
    let mut rng = Rng(seed);
    let mut nodes: Vec<[i32; 2]> = (0..side * side)
        .map(|i| {
            let (x, y) = ((i % side) as i32, (i / side) as i32);
            [-900_000_000 + x * 4_200 + rng.next(400) as i32, 380_000_000 + y * 3_800 + rng.next(400) as i32]
        })
        .collect();
    // Append a 2-edge private cul-de-sac off corner node 0 (gated at node `priv_gate`).
    let priv_gate = nodes.len() as u32;
    let priv_end = priv_gate + 1;
    nodes.push([-900_004_000, 380_000_000]);
    nodes.push([-900_008_000, 380_000_000]);

    let mut net = Network::new(&nodes);
    for flag in net.flags.iter_mut().take((side * side) as usize) {
        *flag = match rng.next(7) {
            0 => N_SIGNALS,
            1 => N_STOP_ALL,
            2 => N_STOP,
            _ => 0,
        };
    }
    net.flags[priv_gate as usize] = N_PRIVATE_BIKE | sidewinder_core::kinds::N_BLOCKS_BIKE;

    for y in 0..side {
        for x in 0..side {
            let a = y * side + x;
            let mut add = |b: u32, rng: &mut Rng| {
                let s = net.edge(a, b);
                if left_hand {
                    s.way.flags3 |= graph::W3_LEFT_HAND;
                }
                match rng.next(7) {
                    0 => {
                        s.way.road_class = RoadClass::Primary as u8;
                        s.way.level = BUSY;
                    }
                    1 => {
                        s.way.road_class = RoadClass::Secondary as u8;
                        s.way.level = BUSY;
                        s.way.maxspeed_fwd = 60.0;
                        s.way.maxspeed_bwd = 60.0;
                    }
                    2 => {
                        s.way.road_class = RoadClass::Tertiary as u8;
                        s.way.level = MODERATE;
                    }
                    3 => {
                        s.way.road_class = RoadClass::Cycleway as u8;
                        s.way.level = QUIET;
                    }
                    4 => {
                        s.way.road_class = RoadClass::Service as u8;
                        s.way.flags3 |= graph::W3_ALLEY;
                    }
                    _ => {
                        s.way.road_class = RoadClass::Residential as u8;
                        s.way.level = QUIET;
                    }
                }
                if rng.next(9) == 0 {
                    // One-way bike street without foot pushing backward.
                    s.way.flags &= !graph::W_BIKE_BWD;
                    s.way.foot &= !graph::FOOT_BWD;
                }
                if rng.next(4) == 0 {
                    s.area |= graph::AREA_PARK;
                }
                if rng.next(5) == 0 {
                    s.area |= graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE;
                }
                if rng.next(4) == 0 {
                    s.climb.avg_slope = 5.0; // 5% slope
                }
            };
            if x + 1 < side {
                add(a + 1, &mut rng);
            }
            if y + 1 < side {
                add(a + side, &mut rng);
            }
        }
    }
    let e_gate_in = net.streets.len() as u32;
    net.edge(0, priv_gate);
    let e_priv = net.streets.len() as u32;
    let s_priv = net.edge(priv_gate, priv_end);
    s_priv.way.flags &= !(graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD);

    let mut g = net.build();

    // Attach `rider_ends` for `e_priv` (area 1) and `e_gate_in` (area 1 so gate opens).
    let opened_way = RiderWay {
        way: g.edge_way(e_priv as usize),
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD,
        foot: graph::FOOT_FWD | graph::FOOT_BWD,
        foot_priority: 10,
        flags3: graph::W3_PRIVATE,
        _pad: [0; 3],
    };
    g.rider_ways = vec![opened_way].leak();
    let words = g.n_edges().div_ceil(32);
    let mut end_bits = vec![0u32; words * 2];
    end_bits[(e_priv as usize) / 32] |= 1 << (e_priv % 32);
    g.rider_end_bits = end_bits.leak();
    g.bike_ends = vec![[e_gate_in, 1], [e_priv, 1]].leak();

    // Add a couple of direct bike turn bans and a 3-edge bike via-way ban.
    let mut node_flags = g.node_flags.to_vec();
    let mut turn_bans = Vec::new();
    let mut via_seqs = Vec::new();
    for v in 0..side * side {
        let arcs = g.out_arcs(v);
        if arcs.len() >= 3 {
            let de_in = arcs[0] ^ 1;
            let de_out = arcs[1];
            if turn_bans.len() < 4 && de_out != de_in ^ 1 {
                turn_bans.push([de_in, de_out]);
                node_flags[v as usize] |= u32::from(N_TURN_BAN);
            } else if via_seqs.len() < 2 && de_out != de_in ^ 1 {
                let u = g.head(de_out);
                if let Some(&third) = g.out_arcs(u).iter().find(|&&a| a != de_out ^ 1) {
                    via_seqs.push(vec![de_in, de_out, third]);
                }
            }
        }
    }
    turn_bans.sort_unstable();
    turn_bans.dedup();
    g.turn_bans = turn_bans.leak();
    let ex = via_bans::expand(&via_seqs, g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    for v in ex.junctions {
        node_flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = node_flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
    g
}

/// Builds a rich car network with mixed road classes, adjacent non-car footways,
/// tolls, ferries, one-ways, roundabouts, signals (including short `< 40 m`
/// signal-cluster links), stops, give-ways, car barriers, car turn bans,
/// car via-way bans, and three `car::Ends` enclaves.
fn rich_car_network(seed: u32, side: u32, left_hand: bool) -> (Graph, [u32; 3]) {
    let mut rng = Rng(seed);
    let mut nodes: Vec<[i32; 2]> = Vec::new();
    for y in 0..side {
        for x in 0..side {
            // Make column 2 -> 3 a ~22 m short link between signalized junctions
            // so `signal_cluster_m` (40 m) triggers on real car turns.
            let lon = -900_000_000
                + match x {
                    0 => 0,
                    1 => 4_500,
                    2 => 9_000,
                    3 => 9_250, // ~22 m east of x=2
                    k => 9_250 + (k as i32 - 3) * 4_500,
                };
            let lat = 380_000_000 + y as i32 * 4_000 + rng.next(250) as i32;
            nodes.push([lon, lat]);
        }
    }
    // Add 3 private enclaves attached to corners (0), (side-1), and (side*side-1).
    let encl_anchors = [0u32, side - 1, side * side - 1];
    let mut encl_nodes = [0u32; 3];
    for (idx, &anchor) in encl_anchors.iter().enumerate() {
        let base = nodes[anchor as usize];
        let n_id = nodes.len() as u32;
        nodes.push([base[0] + (idx as i32 + 1) * 2_000, base[1] - 3_500]);
        encl_nodes[idx] = n_id;
    }
    // Add 2 pure footway stub nodes attached to interior car intersections.
    let fw_node_a = nodes.len() as u32;
    nodes.push([nodes[(side + 1) as usize][0], nodes[(side + 1) as usize][1] + 2_000]);
    let fw_node_b = nodes.len() as u32;
    nodes.push([nodes[(2 * side + 2) as usize][0] + 2_000, nodes[(2 * side + 2) as usize][1]]);

    let mut net = Network::new(&nodes);
    for y in 0..side {
        for x in 0..side {
            let v = (y * side + x) as usize;
            net.flags[v] = if x == 2 || x == 3 {
                N_SIGNALS
            } else {
                match rng.next(7) {
                    0 => N_SIGNALS,
                    1 => N_STOP,
                    2 => N_STOP_ALL,
                    3 => N_GIVE_WAY,
                    _ => 0,
                }
            };
        }
    }
    // Place one car barrier on an interior node (allowing only U-turns there).
    if side >= 6 {
        net.flags[(side * 4 + 4) as usize] = N_BLOCKS_CAR;
    }

    let classes = [
        RoadClass::Motorway,
        RoadClass::Trunk,
        RoadClass::Primary,
        RoadClass::Secondary,
        RoadClass::Tertiary,
        RoadClass::Residential,
        RoadClass::Service,
    ];
    let mut car_way_specs: Vec<CarWay> = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let a = y * side + x;
            let mut add = |b: u32, rng: &mut Rng| {
                let s = net.edge(a, b);
                let rc = classes[rng.next(classes.len() as u32) as usize];
                s.way.road_class = rc as u8;
                if left_hand {
                    s.way.flags3 |= graph::W3_LEFT_HAND;
                }
                if rng.next(10) == 0 {
                    s.way.flags |= graph::W_ROUNDABOUT;
                }
                if rng.next(3) == 0 {
                    s.climb.up = 12.0;
                }
                let spd = match rc {
                    RoadClass::Motorway => 110,
                    RoadClass::Trunk => 90,
                    RoadClass::Primary => 70,
                    RoadClass::Secondary => 55,
                    RoadClass::Tertiary => 50,
                    RoadClass::Residential => 35,
                    _ => 25,
                };
                let (fwd, bwd) = if rng.next(11) == 0 { (spd, 0) } else { (spd, spd) };
                let flags = match rng.next(9) {
                    0 => CAR_TOLL,
                    1 => CAR_FERRY,
                    2 => CAR_TOLL | CAR_FERRY,
                    3 => CAR_ENDS_FWD,
                    4 => CAR_ENDS_BWD,
                    _ => 0,
                };
                car_way_specs.push(CarWay { fwd, bwd, flags, _pad: 0 });
            };
            if x + 1 < side {
                add(a + 1, &mut rng);
            }
            if y + 1 < side {
                add(a + side, &mut rng);
            }
        }
    }

    // Add 3 private car enclave edges (`CAR_ENDS_ONLY`, areas 1, 2, 3).
    let mut encl_edges = [0u32; 3];
    let mut car_ends_rows: Vec<[u32; 2]> = Vec::new();
    for (idx, (&anchor, &node)) in encl_anchors.iter().zip(&encl_nodes).enumerate() {
        let e = net.streets.len() as u32;
        let s = net.edge(anchor, node);
        s.way.road_class = RoadClass::Service as u8;
        if left_hand {
            s.way.flags3 |= graph::W3_LEFT_HAND;
        }
        car_way_specs.push(CarWay {
            fwd: 25,
            bwd: 25,
            flags: CAR_ENDS_ONLY,
            _pad: 0,
        });
        encl_edges[idx] = e;
        car_ends_rows.push([e, (idx + 1) as u32]);
    }
    // Also register any directional ends-only interior edges in area 4.
    for (e, cw) in car_way_specs.iter().enumerate() {
        if cw.flags & (CAR_ENDS_FWD | CAR_ENDS_BWD) != 0 {
            car_ends_rows.push([e as u32, 4]);
        }
    }
    car_ends_rows.sort_unstable_by_key(|r| r[0]);

    // Add 2 non-car footways meeting interior car intersections (`fwd=0, bwd=0`).
    for (u, v) in [(side + 1, fw_node_a), (2 * side + 2, fw_node_b)] {
        let s = net.edge(u, v);
        s.way.road_class = RoadClass::Footway as u8;
        car_way_specs.push(CarWay {
            fwd: 0,
            bwd: 0,
            flags: 0,
            _pad: 0,
        });
    }

    let mut g = net.build();
    g.car_roads = true;
    g.car_ways = car_way_specs.leak();
    g.car_ends = car_ends_rows.leak();

    // Add car turn bans and car via-way bans.
    let mut node_flags = g.node_flags.to_vec();
    let mut car_turn_bans = Vec::new();
    let mut car_via_seqs = Vec::new();
    for v in 0..side * side {
        if node_flags[v as usize] & u32::from(N_BLOCKS_CAR) != 0 {
            continue;
        }
        let arcs: Vec<u32> = g.out_arcs(v).iter().copied().filter(|&a| car::usable(&g, a)).collect();
        if arcs.len() >= 3 {
            let de_in = arcs[0] ^ 1;
            let de_out = arcs[1];
            if !car::usable(&g, de_in) || de_out == de_in ^ 1 {
                continue;
            }
            if car_turn_bans.len() < 3 {
                car_turn_bans.push([de_in, de_out]);
                node_flags[v as usize] |= u32::from(N_CAR_BAN);
            } else if car_via_seqs.len() < 2 {
                let u = g.head(de_out);
                if let Some(&third) = g.out_arcs(u).iter().find(|&&a| a != de_out ^ 1 && car::usable(&g, a)) {
                    car_via_seqs.push(vec![de_in, de_out, third]);
                }
            }
        }
    }
    car_turn_bans.sort_unstable();
    car_turn_bans.dedup();
    g.car_turn_bans = car_turn_bans.leak();
    let ex = via_bans::expand(&car_via_seqs, g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    for v in ex.junctions {
        node_flags[v as usize] |= u32::from(N_CAR_BAN);
    }
    g.node_flags = node_flags.leak();
    g.car_via_states = ex.states.leak();
    g.car_via_turns = ex.turns.leak();
    g.car_via_back = ex.back.leak();
    g.car_via_clones = ex.clones.leak();
    (g, encl_edges)
}

#[test]
fn bike_split_turn_admissibility_parity_and_settle_reduction() {
    let mut total_old_settled = 0usize;
    let mut total_new_settled = 0usize;

    for (seed, left_hand) in [(0x1234_5678u32, false), (0x8765_4321u32, true)] {
        let g = rich_bike_network(seed, 8, left_hand);
        let safer = Params::builtin("safer", None).unwrap();
        let safer_1600 = Params {
            distance_influence: 1600.0,
            ..safer.clone()
        };
        let direct = Params::builtin("direct", None).unwrap();
        let explore = Params::builtin("explore", None).unwrap();
        let pool_entries = [
            ("safer", safer.clone()),
            ("safer-at-1600", safer_1600),
            ("direct", direct.clone()),
            ("explore", explore.clone()),
        ];

        let dir_old = std::env::temp_dir().join(format!("sw-split-bike-old-{seed}-{}", std::process::id()));
        let dir_new = std::env::temp_dir().join(format!("sw-split-bike-new-{seed}-{}", std::process::id()));
        let old_pool = write_pool_variant(&g, &dir_old, &pool_entries, true);
        let new_pool = write_pool_variant(&g, &dir_new, &pool_entries, false);
        assert!(old_pool.refused.is_empty(), "{:?}", old_pool.refused);
        assert!(new_pool.refused.is_empty(), "{:?}", new_pool.refused);

        let profiles: Vec<(&str, Params)> = vec![
            ("safer", safer.clone()),
            ("direct", direct.clone()),
            ("explore", explore.clone()),
            (
                "safer-retry-800",
                Params {
                    distance_influence: 800.0,
                    detour_cap: 0.0,
                    ..safer.clone()
                },
            ),
            (
                "safer-new-rider",
                Params::for_request("bike", "calm", true, false, "any", false, false).unwrap(),
            ),
            ("safer-cargo", Params::for_request("bike", "calm", false, true, "any", false, false).unwrap()),
            (
                "safer-hills-avoid",
                Params::for_request("bike", "calm", false, false, "avoid", false, false).unwrap(),
            ),
            (
                "safer-hills-seek",
                Params::for_request("bike", "calm", false, false, "seek", false, false).unwrap(),
            ),
            (
                "custom-dials",
                preferences::on(&safer, "Safer", r#"{"busy": 2, "crossings": 2, "turns": 0.5, "parks": 2, "detour": 0.5}"#).unwrap(),
            ),
        ];

        let overlay = Arc::new(Overlay::with_blocked(vec![(4, 25.0), (11, 60.0), (19, 15.0)], vec![7]));
        let mut rng = Rng(seed ^ 0xA5A5_5A5A);
        let n_edges = g.n_edges() as u32;
        let mut pairs: Vec<(Snap, Snap)> = vec![
            // 0-hop same-edge query
            (at(&g, 5, 0.2), at(&g, 5, 0.8)),
            // 1-hop adjacent-edge query
            (at(&g, 0, 0.5), at(&g, 1, 0.5)),
            // Corner-to-corner multi-hop + private cul-de-sac endpoint
            (at(&g, n_edges - 1, 0.6), at(&g, n_edges / 2, 0.4)),
            (at(&g, n_edges / 2, 0.4), at(&g, n_edges - 1, 0.6)),
        ];
        for _ in 0..16 {
            pairs.push((
                at(&g, rng.next(n_edges), rng.next(11) as f64 / 10.0),
                at(&g, rng.next(n_edges), rng.next(11) as f64 / 10.0),
            ));
        }

        let mut search = Search::new(&g);
        let mut tree_plain = Tree::new(&g);
        let mut tree_guided = Tree::new(&g);
        let (mut q_old, mut q_new) = (Query::default(), Query::default());

        for (label, p) in profiles {
            let p = Params {
                long_leg_m: 0.0,
                long_leg_weight: 1.0,
                ..p
            };
            let est_old = old_pool.potential_for(&g, &p).unwrap();
            let est_new = new_pool.potential_for(&g, &p).unwrap();

            // Check `pot_split >= pot_old` at every junction on base profiles.
            if matches!(label, "safer" | "direct" | "explore") {
                let target_v = (g.n_nodes() / 2) as u32;
                q_old.prepare(&est_old.potentials, &[(target_v, 0.0)]);
                q_new.prepare(&est_new.potentials, &[(target_v, 0.0)]);
                for v in 0..g.n_nodes() as u32 {
                    let o = q_old.get(&est_old.potentials, v);
                    let n = q_new.get(&est_new.potentials, v);
                    assert!(n >= o, "seed {seed} {label} node {v}: split {n} < old {o}");
                }
            }

            let base = Metric::cached(&g, p.clone());
            for (idx, (src, dst)) in pairs.iter().enumerate() {
                let view = View::for_leg(&base, src.edge, dst.edge);
                for use_overlay in [false, true] {
                    if use_overlay && idx >= 6 {
                        continue;
                    }
                    let mut m_base = match &view {
                        Some(v) => base.with_rider_view(v.clone()),
                        None => base.clone(),
                    };
                    if use_overlay {
                        m_base = m_base.with_overlay(overlay.clone());
                    }
                    let m_old = m_base.clone().with_potential(Some(est_old.clone()));
                    let m_new = m_base.clone().with_potential(Some(est_new.clone()));

                    let exact = unguided_dijkstra(&mut search, &g, &m_base, src, dst);
                    let r_old = search.route(&g, &m_old, src, dst);
                    let s_old = search.settled;
                    let r_new = search.route(&g, &m_new, src, dst);
                    let s_new = search.settled;

                    let ctx = format!("seed {seed} {label} pair {idx} overlay {use_overlay}");
                    assert_eq!(r_old.is_some(), exact.is_some(), "{ctx}");
                    assert_eq!(r_new.is_some(), exact.is_some(), "{ctx}");
                    if let (Some(ex), Some(ro), Some(rn)) = (exact, r_old, r_new) {
                        close(f64::from(ro.weight), f64::from(ex), &format!("{ctx} old"));
                        close(f64::from(rn.weight), f64::from(ex), &format!("{ctx} new"));
                        if label == "safer" && !use_overlay {
                            total_old_settled += s_old;
                            total_new_settled += s_new;
                        }
                        // Also verify Tree::forward_to and Tree::backward_from parity with split-turn potentials!
                        if !use_overlay && idx < 4 && matches!(label, "safer" | "custom-dials") {
                            let limit = ex * 1.15 + 1.0;
                            let mut plain_tree_m = m_base.clone();
                            plain_tree_m.potential = None;
                            plain_tree_m.min_per_m = 0.0;
                            tree_plain.forward(&g, &plain_tree_m, src, dst.point, limit);
                            tree_guided.forward_to(&g, &m_new, src, dst, limit);
                            let pf = tree_plain.to_point(&g, &plain_tree_m, dst).map(|x| x.0);
                            let gf = tree_guided.to_point(&g, &m_new, dst).map(|x| x.0);
                            assert_eq!(gf.is_some(), pf.is_some(), "{ctx} forward_to");
                            if let (Some(a), Some(b)) = (gf, pf) {
                                close(f64::from(a), f64::from(b), &format!("{ctx} forward_to"));
                            }
                            tree_plain.backward(&g, &plain_tree_m, dst, src.point, limit);
                            tree_guided.backward_from(&g, &m_new, dst, src, limit);
                            let pb = tree_plain.from_point(&g, &plain_tree_m, src).map(|x| x.0);
                            let gb = tree_guided.from_point(&g, &m_new, src).map(|x| x.0);
                            assert_eq!(gb.is_some(), pb.is_some(), "{ctx} backward_from");
                            if let (Some(a), Some(b)) = (gb, pb) {
                                close(f64::from(a), f64::from(b), &format!("{ctx} backward_from"));
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir_old);
        let _ = std::fs::remove_dir_all(&dir_new);
    }
    assert!(
        total_new_settled < total_old_settled,
        "expected split-turn a+b to settle strictly fewer states on bike network: new={total_new_settled} vs old={total_old_settled}"
    );
}

#[test]
fn car_least_turn_split_admissibility_parity_and_settle_reduction() {
    let mut total_old_settled = 0usize;
    let mut total_new_settled = 0usize;

    for (seed, left_hand) in [(0xC4A7_1001u32, false), (0xC4A7_2002u32, true)] {
        let (g, encl_edges) = rich_car_network(seed, 7, left_hand);
        let car_base = Params::builtin("car", None).unwrap();
        let dir_old = std::env::temp_dir().join(format!("sw-split-car-old-{seed}-{}", std::process::id()));
        let dir_new = std::env::temp_dir().join(format!("sw-split-car-new-{seed}-{}", std::process::id()));
        let old_pool = write_pool_variant(&g, &dir_old, &[("car", car_base.clone())], true);
        let new_pool = write_pool_variant(&g, &dir_new, &[("car", car_base.clone())], false);
        assert!(old_pool.refused.is_empty(), "{:?}", old_pool.refused);
        assert!(new_pool.refused.is_empty(), "{:?}", new_pool.refused);
        assert!(!old_pool.profiles[0].least_turn && !old_pool.profiles[0].turn_split);
        assert!(new_pool.profiles[0].least_turn && new_pool.profiles[0].turn_split);
        assert_eq!(new_pool.profiles[0].car_knobs, Some(*car::knobs()));

        let car_variants: Vec<(&str, Params)> = vec![
            ("car", car_base.clone()),
            ("car-no-highways", Params::builtin("car-no-highways", None).unwrap()),
            ("car-fewer-turns", Params::builtin("car-fewer-turns", None).unwrap()),
            ("car-blank", Params::builtin("car-blank", None).unwrap()),
            (
                "avoidTolls",
                preferences::resolve(
                    "car",
                    Some("fastest"),
                    None,
                    Modifiers {
                        avoid_tolls: true,
                        ..Default::default()
                    },
                )
                .unwrap()
                .params,
            ),
            (
                "avoidFerries",
                preferences::resolve(
                    "car",
                    Some("fastest"),
                    None,
                    Modifiers {
                        avoid_ferries: true,
                        ..Default::default()
                    },
                )
                .unwrap()
                .params,
            ),
            (
                "motorways-0.25",
                preferences::resolve("car", Some("fastest"), Some(&json!({"motorways": 0.25})), Modifiers::default())
                    .unwrap()
                    .params,
            ),
            (
                "flat",
                Params {
                    hills: "avoid".into(),
                    hills_strength: 1.5,
                    ..car_base.clone()
                },
            ),
            (
                "lower-uturn",
                Params {
                    u_turn: 10.0,
                    ..car_base.clone()
                },
            ),
            (
                "turns-flag-false",
                Params {
                    turns: false,
                    ..car_base.clone()
                },
            ),
        ];

        // Verify `w_s == INF => w_t == INF` and `turn_s == INF => turn_t == INF`
        // for every bounded car variant against base `car`.
        let m_car_src = Metric::lazy(&g, car_base.clone());
        let ws_base = customize::direction_weights(&m_car_src, false);
        for (label, p) in &car_variants {
            let (divide, _) = cost::bound(&car_base, p, true).expect(label);
            let mt = Metric::lazy(&g, p.clone());
            for de in 0..g.n_edges() as u32 * 2 {
                if !ws_base[de as usize].is_finite() {
                    assert!(!mt.weight(de).is_finite(), "{label} dir {de}: finite in target, INF in source");
                }
                for &next in g.out_arcs(g.head(de)) {
                    let ts = m_car_src.turn(de, next);
                    let tt = mt.turn(de, next);
                    if !ts.is_finite() {
                        assert!(!tt.is_finite(), "{label} turn {de}->{next}: finite in target, INF in source");
                    } else {
                        assert!(tt * divide >= ts * (1.0 - 1e-5), "{label} turn {de}->{next}: {tt} * {divide} < {ts}");
                    }
                }
            }
        }

        // Check `pot_car_split >= pot_car_old` at every junction.
        let est_old_car = old_pool.potential_for(&g, &car_base).unwrap();
        let est_new_car = new_pool.potential_for(&g, &car_base).unwrap();
        let (mut q_old, mut q_new) = (Query::default(), Query::default());
        for target_v in [0u32, (g.n_nodes() / 2) as u32] {
            q_old.prepare(&est_old_car.potentials, &[(target_v, 0.0)]);
            q_new.prepare(&est_new_car.potentials, &[(target_v, 0.0)]);
            for v in 0..g.n_nodes() as u32 {
                let o = q_old.get(&est_old_car.potentials, v);
                let n = q_new.get(&est_new_car.potentials, v);
                assert!(n >= o, "seed {seed} car node {v}: split {n} < old {o}");
            }
        }

        let overlay = Arc::new(Overlay::with_blocked(vec![(3, 30.0), (14, 50.0)], vec![9]));
        let mut rng = Rng(seed ^ 0x55AA_33CC);
        let car_edges: Vec<u32> = (0..g.n_edges() as u32)
            .filter(|&e| car::usable(&g, e * 2) || car::usable(&g, e * 2 + 1))
            .collect();
        let mut pairs: Vec<(Snap, Snap)> = vec![
            // 0-hop same-edge
            (at(&g, car_edges[2], 0.2), at(&g, car_edges[2], 0.8)),
            // 1-hop adjacent
            (at(&g, car_edges[0], 0.5), at(&g, car_edges[1], 0.5)),
            // Private car enclave origin -> private car enclave dest (enclave 3 stays blocked)
            (at(&g, encl_edges[0], 0.6), at(&g, encl_edges[1], 0.6)),
            (at(&g, encl_edges[1], 0.4), at(&g, encl_edges[2], 0.5)),
            // Across the signal-cluster columns (x=0 -> x=6)
            (at(&g, car_edges[0], 0.3), at(&g, car_edges[car_edges.len() - 5], 0.7)),
        ];
        for _ in 0..15 {
            let e1 = car_edges[rng.next(car_edges.len() as u32) as usize];
            let e2 = car_edges[rng.next(car_edges.len() as u32) as usize];
            pairs.push((at(&g, e1, rng.next(11) as f64 / 10.0), at(&g, e2, rng.next(11) as f64 / 10.0)));
        }

        let mut search = Search::new(&g);
        let mut tree_plain = Tree::new(&g);
        let mut tree_guided = Tree::new(&g);

        for (label, p) in car_variants {
            let est_old = old_pool.potential_for(&g, &p).unwrap();
            let est_new = new_pool.potential_for(&g, &p).unwrap();
            let base = Metric::cached(&g, p.clone());

            // Direct per-direction admissibility check on `car` and `car-fewer-turns` (without via bans interfering).
            if matches!(label, "car" | "car-no-highways" | "lower-uturn" | "avoidTolls") {
                let dst = &pairs[4].1;
                let ends = car::Ends::of(&base, pairs[4].0.edge, dst.edge);
                let part = |de: u32, share: f64| {
                    if base.usable(de) && ends.admits(&g, de) {
                        (f64::from(base.weight(de)) * share) as f32
                    } else {
                        f32::INFINITY
                    }
                };
                let seeds = [
                    (g.edge_from(dst.edge as usize), part(dst.edge * 2, dst.frac)),
                    (g.edge_to(dst.edge as usize), part(dst.edge * 2 + 1, 1.0 - dst.frac)),
                ];
                q_new.prepare(&est_new.potentials, &seeds);
                let last_m = f64::from(g.edge_len(dst.edge as usize));
                let rem = exact_remaining_from_dirs(&g, &base, dst, Some(&ends));
                for (de, &best) in rem.iter().enumerate() {
                    if !best.is_finite() {
                        continue;
                    }
                    let v = g.head(de as u32);
                    let metres = (graph::haversine(g.coord(v), dst.point) - last_m).max(0.0);
                    let est = f64::from(q_new.get(&est_new.potentials, v) / est_new.divide) + f64::from(est_new.per_m) * metres;
                    assert!(
                        est <= best * (1.0 + 1e-5) + 1e-3,
                        "seed {seed} {label} dir {de} -> node {v}: est {est} > remaining {best}"
                    );
                }
            }

            for (idx, (src, dst)) in pairs.iter().enumerate() {
                for use_overlay in [false, true] {
                    if use_overlay && idx >= 5 {
                        continue;
                    }
                    let m_base = if use_overlay { base.with_overlay(overlay.clone()) } else { base.clone() };
                    let m_old = m_base.clone().with_potential(Some(est_old.clone()));
                    let m_new = m_base.clone().with_potential(Some(est_new.clone()));

                    let exact = unguided_dijkstra(&mut search, &g, &m_base, src, dst);
                    let r_old = search.route(&g, &m_old, src, dst);
                    let s_old = search.settled;
                    let r_new = search.route(&g, &m_new, src, dst);
                    let s_new = search.settled;

                    let ctx = format!("seed {seed} {label} pair {idx} overlay {use_overlay}");
                    assert_eq!(r_old.is_some(), exact.is_some(), "{ctx}");
                    assert_eq!(r_new.is_some(), exact.is_some(), "{ctx}");
                    if let (Some(ex), Some(ro), Some(rn)) = (exact, r_old, r_new) {
                        close(f64::from(ro.weight), f64::from(ex), &format!("{ctx} old"));
                        close(f64::from(rn.weight), f64::from(ex), &format!("{ctx} new"));
                        if label == "car" && !use_overlay {
                            total_old_settled += s_old;
                            total_new_settled += s_new;
                        }
                        if !use_overlay && idx < 4 && matches!(label, "car" | "car-no-highways") {
                            let limit = ex * 1.15 + 1.0;
                            let mut plain_tree_m = m_base.clone();
                            plain_tree_m.potential = None;
                            plain_tree_m.min_per_m = 0.0;
                            tree_plain.forward(&g, &plain_tree_m, src, dst.point, limit);
                            tree_guided.forward_to(&g, &m_new, src, dst, limit);
                            let pf = tree_plain.to_point(&g, &plain_tree_m, dst).map(|x| x.0);
                            let gf = tree_guided.to_point(&g, &m_new, dst).map(|x| x.0);
                            assert_eq!(gf.is_some(), pf.is_some(), "{ctx} forward_to");
                            if let (Some(a), Some(b)) = (gf, pf) {
                                close(f64::from(a), f64::from(b), &format!("{ctx} forward_to"));
                            }
                            tree_plain.backward(&g, &plain_tree_m, dst, src.point, limit);
                            tree_guided.backward_from(&g, &m_new, dst, src, limit);
                            let pb = tree_plain.from_point(&g, &plain_tree_m, src).map(|x| x.0);
                            let gb = tree_guided.from_point(&g, &m_new, src).map(|x| x.0);
                            assert_eq!(gb.is_some(), pb.is_some(), "{ctx} backward_from");
                            if let (Some(a), Some(b)) = (gb, pb) {
                                close(f64::from(a), f64::from(b), &format!("{ctx} backward_from"));
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir_old);
        let _ = std::fs::remove_dir_all(&dir_new);
    }
    assert!(
        total_new_settled < total_old_settled,
        "expected car least_turn split-turn to settle strictly fewer states: new={total_new_settled} vs old={total_old_settled}"
    );
}

#[test]
fn car_lowering_with_turns_edge_cases() {
    let car = Params::builtin("car", None).unwrap();
    let no_hw = Params::builtin("car-no-highways", None).unwrap();
    let fewer = Params::builtin("car-fewer-turns", None).unwrap();
    let blank = Params::builtin("car-blank", None).unwrap();

    // Base `car` (`least_turn: true`) tightly bounds every shipped car style and modifier.
    assert_eq!(cost::bound(&car, &no_hw, true), Some((1.0, 0.0)));
    assert_eq!(cost::bound(&car, &fewer, true), Some((1.0, 0.0)));
    let (blank_div, blank_per_m) = cost::bound(&car, &blank, true).unwrap();
    assert_eq!(blank_div, 1.0);
    assert!((blank_per_m - 0.02).abs() < 1e-4);

    // Lowering `u_turn` raises `divide`; zeroing `u_turn` or lifting infinite `u_turn` returns None.
    let half_uturn = Params { u_turn: 10.0, ..car.clone() };
    assert_eq!(cost::bound(&car, &half_uturn, true), Some((2.0, 0.0)));
    assert_eq!(cost::bound(&car, &Params { u_turn: 0.0, ..car.clone() }, true), None);
    let inf_uturn = Params {
        u_turn: cost::INF,
        ..car.clone()
    };
    assert_eq!(cost::bound(&car, &inf_uturn, true), Some((1.0, 0.0)));
    assert_eq!(cost::bound(&inf_uturn, &car, true), None);

    // `car_turn_extra` / `car_turn_per_km` lowering under `with_turns = true`.
    assert_eq!(cost::bound(&blank, &car, true), None);
    let half_blank = Params {
        car_turn_extra: 5.0,
        ..blank.clone()
    };
    assert_eq!(cost::bound(&blank, &half_blank, true).unwrap().0, 2.0);
    let half_fewer = Params {
        car_turn_per_km: 2.75,
        car_turn_max: 150.0,
        ..fewer.clone()
    };
    assert_eq!(cost::bound(&fewer, &half_fewer, true), Some((2.0, 0.0)));
    assert_eq!(cost::bound(&fewer, &car, true), None);

    // `Metric::for_drive_leg` must never lower `car_turn_extra` even if a caller
    // passes negative `car_turn_per_km`, `NaN`, or negative `straight_m`.
    let mut net = Network::new(&[[0, 0], [10_000, 0]]);
    net.edge(0, 1);
    let g = net.build();
    for (per_km, straight_m) in [(-5.0f32, 10_000.0f64), (f32::NAN, 10_000.0), (5.5, -500.0)] {
        let m = Metric::lazy(
            &g,
            Params {
                car_turn_extra: 10.0,
                car_turn_per_km: per_km,
                ..car.clone()
            },
        );
        let leg = m.for_drive_leg(straight_m);
        assert_eq!(leg.p.car_turn_extra, 10.0, "per_km={per_km}, straight_m={straight_m}");
        assert_eq!(leg.p.car_turn_per_km, 0.0);
    }
}
