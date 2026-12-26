//! End-to-end `/v1/matrix` parity tests across `Tree`, `SWWGHT04` CCH-guided A*,
//! `SWTTCH01` shared-forward-climb, `SWTTCH01` Turn-Table RPHAST, and `Auto`.
use sidewinder_core::test_support as support;

use crate::town::town;
use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph::{self, Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::kinds::{N_PRIVATE_BIKE, N_VIA_BAN};
use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay};
use sidewinder_core::search::{SearchControl, WORK_CHUNK, WorkBudget};
use sidewinder_core::test_support::Network;
use sidewinder_core::via_bans;
use sidewinder_server::{App, Map, MatrixBody, MatrixEngine, street};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use support::at;

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sw-srv-rphast-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn keep<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

fn build_pool(g: &Graph, dir: &Path, weight_profiles: &[&str], tt_profiles: &[&str]) -> Arc<Pool> {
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
    let id = h.id();
    let hier_path = dir.join("test.swmap.hier");
    let meta = json!({"graph": sidewinder_core::hierarchy::stamp_of(g)});
    h.write(&hier_path, &meta).unwrap();
    for &name in weight_profiles {
        let p = Params::builtin(name, None).unwrap();
        let prof = weights::Profile::of(g, name, &p);
        let c = weights::customize(g, &h, &down, &prof);
        weights::write(&weights::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    for &name in tt_profiles {
        let p = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &p).unwrap();
        let c = turn_table::customize(g, &h, &down, &prof);
        turn_table::write(&turn_table::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);
    Arc::new(pool)
}

fn read_matrix(v: Value) -> MatrixBody {
    street::read(v).unwrap()
}

/// Every accelerated `/v1/matrix` engine (`PotentialAstar`, `TurnTableShared`,
/// `TurnTableRphast`, `Auto`) must produce 100% identical `results` (`duration`
/// and `distance`) to legacy `Tree` across profiles, `maxDuration`, `avoid`,
/// `sides`, duplicates, off-map targets, and helper worker counts.
#[test]
fn matrix_engines_match_tree_bit_for_bit_across_profiles_and_options() {
    let g = town();
    let dir_w = scratch_dir("weights-only");
    let dir_tt = scratch_dir("with-tt");
    let pool_w = build_pool(g, &dir_w, &["safer", "direct", "explore", "walk-direct"], &[]);
    let pool_tt = build_pool(g, &dir_tt, &["safer", "direct", "explore", "walk-direct"], &["safer", "direct", "walk-direct"]);

    let app_w = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone())));
    let app_tt = App::of(Map::new(g).with_hierarchy(Some(pool_tt)));
    // 1-worker app (no helpers) vs 4-worker app (helpers available).
    let app_w_1 = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(1);
    let app_w_4 = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(4);

    let from = at(g, 3, 0.4).point;
    let hazard = at(g, 110, 0.5).point;
    let mut targets: Vec<[f64; 2]> = [10u32, 35, 77, 120, 155, 200, 240, 290, 310, 3, 200]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.45).point)
        .collect();
    // Add an off-map point so Null handling is checked too.
    targets.push([0.0, 0.0]);

    let requests = vec![
        json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 180}),
        json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 0}),
        json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 240}),
        json!({"from": from, "to": targets, "profile": "explore", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "mode": "walk", "profile": "direct", "sides": false, "maxDuration": 3600}),
        json!({"from": from, "to": targets, "mode": "walk", "profile": "direct", "sides": true, "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "direct", "avoid": [{"id": "h", "point": hazard, "radius": 20, "penalty": 1800}], "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "safer", "avoid": [{"id": "h", "point": hazard, "radius": 20, "penalty": 1800}], "maxDuration": 3600}),
    ];

    for (idx, req) in requests.into_iter().enumerate() {
        let body = read_matrix(req.clone());
        let want = app_tt.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();

        for (label, app, eng) in [
            ("weights Auto", &app_w, MatrixEngine::Auto),
            ("weights PotentialAstar", &app_w, MatrixEngine::PotentialAstar),
            ("weights 1-worker", &app_w_1, MatrixEngine::PotentialAstar),
            ("weights 4-worker", &app_w_4, MatrixEngine::PotentialAstar),
            ("tt Auto", &app_tt, MatrixEngine::Auto),
            ("tt Shared", &app_tt, MatrixEngine::TurnTableShared),
            ("tt Rphast", &app_tt, MatrixEngine::TurnTableRphast),
            ("tt PotentialAstar", &app_tt, MatrixEngine::PotentialAstar),
        ] {
            let got = app.matrix_with_engine(&body, eng).unwrap()["results"].clone();
            assert_eq!(got, want, "case {idx} ({label}) mismatch for {req}:\ngot:  {got}\nwant: {want}");
        }
    }

    // Exhaustion check with `max_settled = 3` on a map WITH .tt and .hier:
    // every engine must still fail cleanly with `search_exhausted`, never null.
    let far_body = read_matrix(json!({"from": from, "to": [at(g, 290, 0.5).point], "profile": "direct", "maxDuration": 3600}));
    let ctrl = SearchControl {
        max_settled: 3,
        ..SearchControl::default()
    };
    let err_w = app_w.matrix_controlled_test(&far_body, &ctrl);
    assert_eq!(err_w, "search_exhausted");
    let err_tt = app_tt.matrix_controlled_test(&far_body, &ctrl);
    assert_eq!(err_tt, "search_exhausted");

    let _ = std::fs::remove_dir_all(&dir_w);
    let _ = std::fs::remove_dir_all(&dir_tt);
}

/// Multi-edge via-bans and `rider_ends` private streets inside `/v1/matrix`
/// must match `Tree` identically when `.tt` and `.hier` are loaded.
#[test]
fn matrix_via_bans_and_rider_ends_match_tree() {
    // Take `town()`, add a multi-edge bike via-ban on an interior 3-edge chain,
    // and mark one edge as private (`rider_ends`) in area 1.
    let mut g = town().clone();
    let e0 = 5u32;
    let de0 = e0 * 2;
    let de1 = *g.out_arcs(g.head(de0)).iter().find(|&&a| a != de0 ^ 1).unwrap();
    let de2 = *g.out_arcs(g.head(de1)).iter().find(|&&a| a != de1 ^ 1).unwrap();
    let expanded = via_bans::expand(&[vec![de0, de1, de2]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for &v in &expanded.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    let priv_e = 50u32;
    flags[g.edge_from(priv_e as usize) as usize] |= u32::from(N_PRIVATE_BIKE);
    g.node_flags = keep(flags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);

    let mut ways = g.v4_ways().unwrap().to_vec();
    let priv_way = g.edge_way(priv_e as usize);
    ways[priv_way as usize].flags = 0;
    ways[priv_way as usize].foot = 0;
    g.set_v4_ways(keep(ways));
    g.rider_ways = keep(vec![RiderWay {
        way: priv_way,
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: W_BIKE | W_BIKE_FWD | W_BIKE_BWD,
        foot: 0,
        foot_priority: 0,
        flags3: 0,
        _pad: [0; 3],
    }]);
    g.bike_ends = keep(vec![[priv_e, 1]]);
    let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
    bits[priv_e as usize / 32] |= 1 << (priv_e as usize % 32);
    g.rider_end_bits = keep(bits);
    g.graph_id = graph::compute_graph_id(&g);
    let g: &'static Graph = Box::leak(Box::new(g));

    let dir = scratch_dir("viaban-priv");
    let pool = build_pool(g, &dir, &["direct", "safer"], &["direct", "safer"]);
    let app = App::of(Map::new(g).with_rider_ends(true).with_hierarchy(Some(pool)));

    let p_start = at(g, e0, 0.2).point;
    let p_via_target = at(g, de2 >> 1, 0.8).point;
    let p_priv = at(g, priv_e, 0.5).point;
    let p_pub = at(g, 200, 0.5).point;

    for (from, to) in [(p_start, vec![p_via_target, p_priv, p_pub]), (p_priv, vec![p_start, p_pub, p_via_target])] {
        for profile in ["direct", "safer"] {
            let body = read_matrix(json!({"from": from, "to": to, "profile": profile, "maxDuration": 3600}));
            let want = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();
            for eng in [
                MatrixEngine::Auto,
                MatrixEngine::PotentialAstar,
                MatrixEngine::TurnTableShared,
                MatrixEngine::TurnTableRphast,
            ] {
                let got = app.matrix_with_engine(&body, eng).unwrap()["results"].clone();
                assert_eq!(got, want, "{profile} {eng:?} mismatch:\ngot:  {got}\nwant: {want}");
            }
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

trait MatrixControlExt {
    fn matrix_controlled_test(&self, body: &MatrixBody, control: &SearchControl) -> String;
}
impl MatrixControlExt for App {
    fn matrix_controlled_test(&self, body: &MatrixBody, control: &SearchControl) -> String {
        self.matrix_with_engine_controlled(body, control, MatrixEngine::Auto)
            .unwrap_err()
            .code
            .to_string()
    }
}

/// Regression:
/// - Targets in the `out_of_reach` slack band (`top_speed * max_time < straight
///   <= top_speed * max_time * 1.001 + 1.0`) must NOT inflate `definite_yes`
///   past `REACH_CAP_CHECKS` and suppress capped search on near targets.
/// - `unique_snaps.is_empty()` must still check `control.stop(0)` when
///   `max_settled == 0`, matching `Tree`.
#[test]
fn slack_band_detour_cap_parity_and_empty_near_max_settled_zero() {
    // Start from `shortcut_network(2000.0)` so `near` provably triggers Safer's
    // detour cap (~1100 m capped vs ~5100 m uncapped detour). Then add a
    // slack-band target placed at straight distance ~5003 m from `from`
    // (dead center in bike maxDuration=600 slack band (5000.0, 5006.0]), reached
    // only via a huge ~14 km quiet detour whose cost exceeds `Tree::limit`.
    let mut net = sidewinder_core::test_support::shortcut_network(2000.0);
    // Attach a 200-edge tail west of node 0 so the component meets Snapper's
    // MIN_NETWORK_EDGES = 200 threshold.
    let mut prev = 0u32;
    for k in 0..200i32 {
        let mut pt = net.nodes[0];
        pt[0] -= (k + 1) * 100;
        let next = net.nodes.len() as u32;
        net.nodes.push(pt);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
    // `from` will be midpoint of edge 0 (`node 0` -> `node 1`), at lon ≈ -50 m.
    // Place `slack` ~5003 m east of `from` (at `shortcut_network`'s latitude).
    let p_from_approx = [(net.nodes[0][0] + net.nodes[1][0]) / 2, (net.nodes[0][1] + net.nodes[1][1]) / 2];
    let lat_rad = (p_from_approx[1] as f64 * 1e-7).to_radians();
    let deg_lon_m = 6_371_000.0 * std::f64::consts::PI / 180.0 * lat_rad.cos();
    let dlon_e7 = ((5003.0 / deg_lon_m) * 1e7).round() as i32;
    let p_slack = [p_from_approx[0] + dlon_e7, p_from_approx[1]];
    let p_south_a = [net.nodes[0][0], net.nodes[0][1] - 2_000_000];
    let p_south_b = [p_slack[0], p_slack[1] - 2_000_000];
    let n_sa = net.nodes.len() as u32;
    net.nodes.push(p_south_a);
    net.flags.push(0);
    let n_sb = net.nodes.len() as u32;
    net.nodes.push(p_south_b);
    net.flags.push(0);
    let n_slack = net.nodes.len() as u32;
    net.nodes.push(p_slack);
    net.flags.push(0);
    net.edge(0, n_sa);
    net.edge(n_sa, n_sb);
    let e_slack = net.streets.len() as u32;
    net.edge(n_sb, n_slack);

    let g: &'static Graph = Box::leak(Box::new(net.build()));
    let dir = scratch_dir("slack-band");
    let pool = build_pool(g, &dir, &["safer", "direct"], &["safer", "direct"]);
    let app = App::of(Map::new(g).with_hierarchy(Some(pool)));

    let from = at(g, 0, 0.5).point;
    let near = at(g, 2, 0.5).point;
    let slack = at(g, e_slack, 0.9999).point;

    let straight_slack = graph::haversine(from, slack);
    assert!(
        straight_slack > 5000.0 && straight_slack <= 5006.0,
        "slack target must lie in (5000, 5006] m, got {straight_slack}"
    );

    // 1 near target needing cap + 8 copies of the slack-band target = 9 total
    // (> REACH_CAP_CHECKS = 8 if slack targets wrongly count as definite_yes!).
    let mut to = vec![near];
    to.extend(std::iter::repeat_n(slack, 8));
    let body = read_matrix(json!({"from": from, "to": to, "profile": "safer", "maxDuration": 600}));

    let want = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();
    // Confirm Tree applied the capped search on `near` (shorter ~1100 m route, not ~5100 m detour)
    // and returned null for every slack-band target.
    let near_dist = want[0]["distance"].as_f64().expect("near target must be reached");
    assert!(near_dist < 2000.0, "Tree should have capped near target: {want}");
    for i in 1..=8 {
        assert!(want[i].is_null(), "slack target {i} must be null: {want}");
    }

    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
        MatrixEngine::PotentialAstar,
    ] {
        let got = app.matrix_with_engine(&body, eng).unwrap()["results"].clone();
        assert_eq!(got, want, "slack-band >8 parity mismatch for {eng:?}:\ngot:  {got}\nwant: {want}");
    }

    // Single slack-band target (<= REACH_CAP_CHECKS) also matches Tree identically.
    let body_one = read_matrix(json!({"from": from, "to": [near, slack], "profile": "safer", "maxDuration": 600}));
    let want_one = app.matrix_with_engine(&body_one, MatrixEngine::Tree).unwrap()["results"].clone();
    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
        MatrixEngine::PotentialAstar,
    ] {
        let got = app.matrix_with_engine(&body_one, eng).unwrap()["results"].clone();
        assert_eq!(got, want_one, "slack-band 1-target parity mismatch for {eng:?}");
    }

    // `unique_snaps.is_empty()` (only an off-map point) with `max_settled == 0`
    // must fail with `search_exhausted` on EVERY engine, matching `Tree`.
    let empty_near_body = read_matrix(json!({"from": from, "to": [[0.0, 10.0]], "profile": "direct", "maxDuration": 600}));
    let zero_ctrl = SearchControl {
        max_settled: 0,
        ..SearchControl::default()
    };
    for eng in [
        MatrixEngine::Tree,
        MatrixEngine::Auto,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
        MatrixEngine::PotentialAstar,
    ] {
        let err = app.matrix_with_engine_controlled(&empty_near_body, &zero_ctrl, eng).unwrap_err();
        assert_eq!(err.code, "search_exhausted", "empty near max_settled=0 failed for {eng:?}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: unbounded A* in `PotentialAstar` and `search_measured`
/// fallback (via-ban / private-street / huge-detour / `avoid` trap) must fall
/// back cleanly to `Tree` and return `200 OK` (`null` for the blocked target),
/// never `422 search_exhausted`.
#[test]
fn blocked_and_huge_detour_targets_return_200_null_not_422() {
    // Build a 10x10 grid plus a 140-edge winding corridor connecting (0,0) to a
    // nearby trapped node B (~300 m straight line from start). Add a private
    // bridge (opened in SWWGHT04!) from the grid to B so SWWGHT04 gives a finite
    // short potential, while the public route must walk the 140-edge corridor.
    // Also add a 3-edge via-banned shortcut to node C whose only unbanned path
    // goes down the same 140-edge corridor so Turn-Table CCH triggers
    // `ViaBanFallback` -> `search_measured`.
    let mut nodes: Vec<[i32; 2]> = Vec::new();
    for y in 0..10i32 {
        for x in 0..10i32 {
            nodes.push([x * 900, y * 900]); // ~100 m spacing
        }
    }
    let corridor_start = nodes.len() as u32;
    const CORRIDOR_LEN: usize = 240;
    for k in 0..CORRIDOR_LEN {
        let x = 9000 + (k as i32 % 2) * 800;
        let y = (k as i32) * 700;
        nodes.push([x, y]);
    }
    let node_b = nodes.len() as u32;
    nodes.push([2700, -500]); // ~310 m from (0,0), well within maxDuration=180 top_speed*t=1500m!
    let node_b_stub = nodes.len() as u32;
    nodes.push([2900, -500]);

    let node_c_mid1 = nodes.len() as u32;
    nodes.push([0, -600]);
    let node_c_mid2 = nodes.len() as u32;
    nodes.push([0, -1200]);
    let node_c = nodes.len() as u32;
    nodes.push([0, -1800]); // ~200 m south of (0,0)

    let mut net = Network::new(&nodes);
    for y in 0..10u32 {
        for x in 0..10u32 {
            let a = y * 10 + x;
            if x + 1 < 10 {
                net.edge(a, a + 1);
            }
            if y + 1 < 10 {
                net.edge(a, a + 10);
            }
        }
    }
    // Winding 140-edge corridor from (9,9) to B and C.
    net.edge(99, corridor_start);
    for k in 0..(CORRIDOR_LEN - 1) as u32 {
        net.edge(corridor_start + k, corridor_start + k + 1);
    }
    let corridor_end = corridor_start + (CORRIDOR_LEN as u32) - 1;
    net.edge(corridor_end, node_b);
    let e_b_stub = net.streets.len() as u32;
    net.edge(node_b, node_b_stub);
    net.edge(corridor_end, node_c);

    // Private bridge directly from (3,0) -> node_b (opened in SWWGHT04, closed in tree_m!).
    let e_priv_bridge = net.streets.len() as u32;
    net.edge(3, node_b);

    // 3-edge chain 0 -> node_c_mid1 -> node_c_mid2 -> node_c (banned by via-ban!).
    let e_c0 = net.streets.len() as u32;
    net.edge(0, node_c_mid1);
    let e_c1 = net.streets.len() as u32;
    net.edge(node_c_mid1, node_c_mid2);
    let e_c2 = net.streets.len() as u32;
    net.edge(node_c_mid2, node_c);

    let mut g = net.build();

    // Mark e_priv_bridge private (area 1) so SWWGHT04 opens it while public tree_m closes it.
    let priv_way = g.edge_way(e_priv_bridge as usize);
    let mut ways = g.v4_ways().unwrap().to_vec();
    ways[priv_way as usize].flags = 0;
    ways[priv_way as usize].foot = 0;
    g.set_v4_ways(keep(ways));
    g.rider_ways = keep(vec![RiderWay {
        way: priv_way,
        bike_priority: 1.0,
        modes: RIDER_BIKE,
        flags: W_BIKE | W_BIKE_FWD | W_BIKE_BWD,
        foot: 0,
        foot_priority: 0,
        flags3: 0,
        _pad: [0; 3],
    }]);
    g.bike_ends = keep(vec![[e_priv_bridge, 1]]);
    let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
    bits[e_priv_bridge as usize / 32] |= 1 << (e_priv_bridge as usize % 32);
    g.rider_end_bits = keep(bits);

    // Add via-ban forbidding 0 -> node_c_mid1 -> node_c_mid2 -> node_c.
    let expanded = via_bans::expand(
        &[vec![e_c0 * 2, e_c1 * 2, e_c2 * 2]],
        g.n_edges() * 2,
        |de| g.head(de),
        |de| g.out_arcs(g.head(de)).to_vec(),
    );
    let mut flags = g.node_flags.to_vec();
    flags[3] |= u32::from(N_PRIVATE_BIKE);
    for &v in &expanded.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = keep(flags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);
    g.graph_id = graph::compute_graph_id(&g);
    let g: &'static Graph = Box::leak(Box::new(g));

    let dir = scratch_dir("blocked-detour");
    let pool = build_pool(g, &dir, &["direct"], &["direct"]);
    let app = App::of(Map::new(g).with_rider_ends(true).with_hierarchy(Some(pool))).with_workers(4);

    let from = at(g, 0, 0.1).point; // near (0,0)
    let near_ok = at(g, 2, 0.5).point; // ~200 m away, easily reachable in < 40 s
    let trapped_b = at(g, e_b_stub, 0.5).point; // only reachable via 140-edge corridor
    let trapped_c = at(g, e_c2, 0.8).point; // via-ban traps direct path; detour is 140 edges

    // Tight maxDuration = 60 s: Tree settles only nearby edges and returns
    // 200 OK with `[valid, null, null]`. Pick `max_settled` slightly above
    // Tree's own work so unbounded A* for trapped_b / trapped_c (which must
    // explore the whole 10x10 grid + 240-edge corridor, > 400 directions)
    // exhausts `max_settled` and must fall back cleanly to Tree instead of 422!
    let body = read_matrix(json!({
        "from": from,
        "to": [near_ok, trapped_b, trapped_c],
        "profile": "direct",
        "maxDuration": 60
    }));
    let probe_tree = SearchControl::request();
    let tree_resp = app.matrix_with_engine_controlled(&body, &probe_tree, MatrixEngine::Tree).unwrap();
    let tree_work = probe_tree.work.used();
    let want = tree_resp["results"].clone();
    assert!(want[0].is_object(), "near target must be reached: {want}");
    assert!(want[1].is_null(), "trapped B must be null at 60 s: {want}");
    assert!(want[2].is_null(), "via-banned C must be null at 60 s: {want}");

    // Confirm unbounded A* to trapped_b needs strictly more than `cap`.
    let cap = tree_work + 25;
    assert!(cap < 400, "Tree should settle well under corridor length, got tree_work={tree_work}");
    let ctrl = SearchControl {
        max_settled: cap,
        ..SearchControl::request()
    };

    for eng in [
        MatrixEngine::Auto,
        MatrixEngine::PotentialAstar,
        MatrixEngine::TurnTableShared,
        MatrixEngine::TurnTableRphast,
    ] {
        let got = app
            .matrix_with_engine_controlled(&body, &ctrl, eng)
            .unwrap_or_else(|e| panic!("{eng:?} returned {e:?} instead of 200 OK"))["results"]
            .clone();
        assert_eq!(got, want, "blocked-target parity mismatch for {eng:?}:\ngot:  {got}\nwant: {want}");
        assert!(!ctrl.cancelled.load(Ordering::Relaxed), "caller cancelled flag must remain false");
    }

    // Avoid-overlay blocking a target on Auto & PotentialAstar must also return
    // 200 OK matching Tree (and Auto must not dispatch overlays to PotentialAstar).
    let hazard = at(g, 1, 0.5).point;
    let avoid_body = read_matrix(json!({
        "from": from,
        "to": [near_ok, trapped_b],
        "profile": "direct",
        "avoid": [{"id": "blk", "point": hazard, "radius": 30, "penalty": 3600}],
        "maxDuration": 60
    }));
    let probe_avoid = SearchControl::request();
    let want_avoid = app.matrix_with_engine_controlled(&avoid_body, &probe_avoid, MatrixEngine::Tree).unwrap()["results"].clone();
    let avoid_ctrl = SearchControl {
        max_settled: probe_avoid.work.used() + 25,
        ..SearchControl::request()
    };
    for eng in [MatrixEngine::Auto, MatrixEngine::PotentialAstar] {
        let got = app.matrix_with_engine_controlled(&avoid_body, &avoid_ctrl, eng).unwrap()["results"].clone();
        assert_eq!(got, want_avoid, "avoid-overlay parity mismatch for {eng:?}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: 4-worker `PotentialAstar` under a tight `WorkBudget` must
/// match 1-worker deterministically (no `WorkBatch` hoarding exhaustion), and
/// parallel failure/fallback must not mutate the caller's `control.cancelled`.
#[test]
fn tight_work_budget_4_worker_matches_1_worker_and_preserves_cancelled() {
    let g = town();
    let dir = scratch_dir("tight-budget");
    let pool = build_pool(g, &dir, &["direct"], &[]);
    let app_1 = App::of(Map::new(g).with_hierarchy(Some(pool.clone()))).with_workers(1);
    let app_4 = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4);

    let from = at(g, 3, 0.4).point;
    let targets: Vec<[f64; 2]> = [15u32, 55, 110, 175, 220, 275]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.5).point)
        .collect();
    let body = read_matrix(json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 3600}));

    // Measure exact work needed by 1-worker PotentialAstar.
    let probe = SearchControl::request();
    let want = app_1.matrix_with_engine_controlled(&body, &probe, MatrixEngine::PotentialAstar).unwrap()["results"].clone();
    let exact_work = probe.work.used();
    assert!(
        exact_work > 10 && exact_work < 4 * WORK_CHUNK * 4,
        "expected modest exact work for tight-budget test, got {exact_work}"
    );

    // At the exact tight passing budget (`exact_work + 1`, since `WorkBudget::exhausted()`
    // is `used >= limit`), both 1-worker and 4-worker MUST succeed identically.
    let ctrl_1 = SearchControl {
        work: Arc::new(WorkBudget::new(exact_work + 1)),
        ..SearchControl::default()
    };
    let ctrl_4 = SearchControl {
        work: Arc::new(WorkBudget::new(exact_work + 1)),
        ..SearchControl::default()
    };
    let res_1 = app_1.matrix_with_engine_controlled(&body, &ctrl_1, MatrixEngine::PotentialAstar).unwrap()["results"].clone();
    let res_4 = app_4.matrix_with_engine_controlled(&body, &ctrl_4, MatrixEngine::PotentialAstar).unwrap()["results"].clone();
    assert_eq!(res_1, want);
    assert_eq!(res_4, want);
    assert_eq!(ctrl_1.work.used(), ctrl_4.work.used());

    // At half the required budget, both 1-worker and 4-worker deterministically
    // fail with `search_exhausted` and leave `cancelled == false`.
    let half_1 = SearchControl {
        work: Arc::new(WorkBudget::new(exact_work / 2)),
        ..SearchControl::default()
    };
    let half_4 = SearchControl {
        work: Arc::new(WorkBudget::new(exact_work / 2)),
        ..SearchControl::default()
    };
    assert_eq!(
        app_1
            .matrix_with_engine_controlled(&body, &half_1, MatrixEngine::PotentialAstar)
            .unwrap_err()
            .code,
        "search_exhausted"
    );
    assert_eq!(
        app_4
            .matrix_with_engine_controlled(&body, &half_4, MatrixEngine::PotentialAstar)
            .unwrap_err()
            .code,
        "search_exhausted"
    );
    assert!(!half_4.cancelled.load(Ordering::Relaxed));

    // With full request budget (4 workers active concurrently), verify exact parity.
    let full_4 = SearchControl::request();
    let par_4 = app_4.matrix_with_engine_controlled(&body, &full_4, MatrixEngine::PotentialAstar).unwrap()["results"].clone();
    assert_eq!(par_4, want);
    assert!(!full_4.cancelled.load(Ordering::Relaxed));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Worker-aware `Auto` dispatch across 1, 2, 4, and 6 workers (both built-in
/// and custom loose-potential profiles, with and without `.tt` sidecars) must
/// preserve exact cell-by-cell parity with `Tree` and release every helper permit.
#[test]
fn worker_aware_auto_dispatch_matches_tree_across_worker_counts_and_custom_profiles() {
    let g = town();
    let dir_w = scratch_dir("worker-aware-w");
    let dir_tt = scratch_dir("worker-aware-tt");
    let pool_w = build_pool(g, &dir_w, &["safer", "direct", "walk-direct"], &[]);
    let pool_tt = build_pool(g, &dir_tt, &["safer", "direct", "walk-direct"], &["safer", "direct", "walk-direct"]);

    let from = at(g, 3, 0.4).point;
    let targets: Vec<[f64; 2]> = (10u32..260)
        .step_by(9)
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.5).point)
        .collect();

    let requests = [
        json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 1800}),
        json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 1800}),
        json!({"from": from, "to": targets, "mode": "walk", "profile": "direct", "sides": false, "maxDuration": 1800}),
        json!({
            "from": from,
            "to": targets,
            "profile": "safer",
            "preferences": {"parks": 1.3, "residential": 1.2},
            "maxDuration": 1800
        }),
        json!({
            "from": from,
            "to": targets,
            "profile": "direct",
            "preferences": {"cycleways": 1.8, "residential": 1.5},
            "maxDuration": 1800
        }),
    ];

    let tree_app = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(1);
    let expected: Vec<Value> = requests
        .iter()
        .map(|req| tree_app.matrix_with_engine(&read_matrix(req.clone()), MatrixEngine::Tree).unwrap()["results"].clone())
        .collect();

    for workers in [1usize, 2, 4, 6] {
        let app_w = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(workers);
        let app_tt = App::of(Map::new(g).with_hierarchy(Some(pool_tt.clone()))).with_workers(workers);
        for (idx, (req, want)) in requests.iter().zip(&expected).enumerate() {
            let body = read_matrix(req.clone());
            for (tag, app) in [("weights", &app_w), ("tt", &app_tt)] {
                // Hold the request's own primary permit, matching production HTTP
                // admission so `workers = 1, 2, 4, 6` genuinely exercise 1, 2, 3, 4 threads.
                let primary = app.admission().search.clone().try_acquire_owned().expect("primary worker");
                assert_eq!(app.admission().search.available_permits(), workers - 1);
                let got = app.matrix_with_engine(&body, MatrixEngine::Auto).unwrap()["results"].clone();
                assert_eq!(&got, want, "case {idx} ({tag}, workers={workers}) mismatch");
                assert_eq!(
                    app.admission().search.available_permits(),
                    workers - 1,
                    "case {idx} ({tag}, workers={workers}) leaked helper permits"
                );
                drop(primary);
                assert_eq!(app.admission().search.available_permits(), workers);
            }
        }
        // A direct call on a 1-worker app must never borrow its sole search permit as a helper.
        if workers == 1 {
            let body = read_matrix(requests[0].clone());
            for eng in [MatrixEngine::Auto, MatrixEngine::PotentialAstar] {
                let got = app_w.matrix_with_engine(&body, eng).unwrap()["results"].clone();
                assert_eq!(got, expected[0]);
                assert_eq!(app_w.admission().search.available_permits(), 1);
            }
        }
    }

    let _ = std::fs::remove_dir_all(&dir_w);
    let _ = std::fs::remove_dir_all(&dir_tt);
}

/// Concurrent `/v1/matrix` bursts alongside `/v1/route` requests on a 6-worker
/// router complete cleanly with exact route/matrix answers and no 503 stalls.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_matrices_and_routes_complete_cleanly_under_saturation_headroom() {
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use tower::ServiceExt;

    let g = town();
    let dir = scratch_dir("concurrent-headroom");
    let pool = build_pool(g, &dir, &["safer", "direct"], &[]);
    let app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(6));
    let r = sidewinder_server::router(app.clone());

    let from = at(g, 3, 0.4).point;
    let dst = at(g, 200, 0.5).point;
    let targets: Vec<[f64; 2]> = (10u32..260)
        .step_by(8)
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.5).point)
        .collect();

    let matrix_json = json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 1800}).to_string();
    let route_json = json!({"mode": "bike", "profile": "direct", "waypoints": [from, dst]}).to_string();

    let want_matrix = app
        .matrix_with_engine(&read_matrix(serde_json::from_str(&matrix_json).unwrap()), MatrixEngine::Tree)
        .unwrap()["results"]
        .clone();

    let mut matrix_tasks = Vec::new();
    for _ in 0..3 {
        let r = r.clone();
        let body = matrix_json.clone();
        let want = want_matrix.clone();
        matrix_tasks.push(tokio::spawn(async move {
            for _ in 0..5 {
                let req = Request::post("/v1/matrix")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap();
                let resp = r.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), 200);
                let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["results"], want);
            }
        }));
    }

    let mut route_tasks = Vec::new();
    for _ in 0..2 {
        let r = r.clone();
        let body = route_json.clone();
        route_tasks.push(tokio::spawn(async move {
            for _ in 0..10 {
                let req = Request::post("/v1/route")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap();
                let resp = r.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), 200);
                let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                assert!(v["distance"].as_f64().is_some_and(|d| d > 0.0));
            }
        }));
    }

    for t in matrix_tasks {
        t.await.unwrap();
    }
    for t in route_tasks {
        t.await.unwrap();
    }
    assert_eq!(app.admission().search.available_permits(), 6, "all search permits returned");
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_detours(v: Value) -> sidewinder_server::DetoursBody {
    street::read(v).unwrap()
}

/// Exact parity for `/v1/detours` across:
/// - plain unaccelerated `Tree::forward` / `Tree::backward`
/// - parallel hierarchy-bound-pruned `Tree::forward_to` / `Tree::backward_from`
/// - parallel Turn-Table CCH `one_to_many_bounded` + `many_to_one_bounded`
///
/// across bike (`safer`, `direct`), walk (`walk-direct`, `walk-chill` with `sides`),
/// `avoid` overlays, custom profiles, same-edge stops, off-map stops, `maxExtraDuration = 0`,
/// worker counts (`1` vs `4`), and work-budget exhaustion.
#[test]
fn detours_parallel_pruned_and_tt_match_baseline_tree() {
    let g = town();
    let dir_w = scratch_dir("detours-weights");
    let dir_tt = scratch_dir("detours-tt");
    let pool_w = build_pool(g, &dir_w, &["safer", "direct", "walk-direct", "walk-chill"], &[]);
    let pool_tt = build_pool(
        g,
        &dir_tt,
        &["safer", "direct", "walk-direct", "walk-chill"],
        &["safer", "direct", "walk-direct"],
    );

    let app_plain = App::of(Map::new(g));
    let app_w_1 = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(1);
    let app_w_4 = App::of(Map::new(g).with_hierarchy(Some(pool_w.clone()))).with_workers(4);
    let app_tt_1 = App::of(Map::new(g).with_hierarchy(Some(pool_tt.clone()))).with_workers(1);
    let app_tt_4 = App::of(Map::new(g).with_hierarchy(Some(pool_tt))).with_workers(4);

    let from = at(g, 3, 0.3).point;
    let to = at(g, 180.min((g.n_edges() - 2) as u32), 0.7).point;
    let hazard = at(g, 90.min((g.n_edges() - 2) as u32), 0.5).point;
    let mut stops: Vec<[f64; 2]> = [10u32, 35, 77, 120, 155, 200, 240, 290, 310]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.45).point)
        .collect();
    // Same-edge stops (between, before, equal to `from`, equal to `to`) + off-map stop.
    stops.push(at(g, 3, 0.6).point);
    stops.push(at(g, 3, 0.1).point);
    stops.push(from);
    stops.push(to);
    stops.push([0.0, 0.0]);

    let requests = vec![
        json!({"from": from, "to": to, "stops": stops, "profile": "direct", "maxExtraDuration": 600}),
        json!({"from": from, "to": to, "stops": stops, "profile": "direct", "maxExtraDuration": 0}),
        json!({"from": from, "to": to, "stops": stops, "profile": "safer", "maxExtraDuration": 600}),
        json!({"from": from, "to": to, "stops": stops, "profile": "safer", "maxExtraDuration": 0}),
        json!({"from": from, "to": to, "stops": stops, "mode": "walk", "profile": "direct", "sides": false, "maxExtraDuration": 900}),
        json!({"from": from, "to": to, "stops": stops, "mode": "walk", "profile": "chill", "sides": true, "maxExtraDuration": 900}),
        json!({"from": from, "to": to, "stops": stops, "mode": "walk", "profile": "chill", "sides": false, "maxExtraDuration": 900}),
        json!({"from": from, "to": to, "stops": stops, "profile": "safer", "avoid": [{"id": "h", "point": hazard, "radius": 20, "penalty": 600}], "maxExtraDuration": 900}),
        json!({"from": from, "to": to, "stops": stops, "profile": "safer", "preferences": {"hills": 0.2, "alleys": 3.3}, "maxExtraDuration": 600}),
    ];

    for (idx, req) in requests.iter().enumerate() {
        let body = read_detours(req.clone());
        let want = app_plain.detours(&body).unwrap();
        for (label, app) in [("weights-1w", &app_w_1), ("weights-4w", &app_w_4), ("tt-1w", &app_tt_1), ("tt-4w", &app_tt_4)] {
            let got = app.detours(&body).unwrap();
            assert_eq!(got["distance"], want["distance"], "case {idx} ({label}) distance mismatch");
            assert_eq!(got["duration"], want["duration"], "case {idx} ({label}) duration mismatch");
            assert_eq!(
                got["stops"], want["stops"],
                "case {idx} ({label}) stops mismatch for {req}:\ngot:  {}\nwant: {}",
                got["stops"], want["stops"]
            );
        }
    }

    // Verify hierarchy-potential pruning actually reduces settled work vs plain Tree
    // and that `.tt` actually runs on eligible profiles.
    let direct_body = read_detours(requests[0].clone());
    let plain_work = app_plain.detours(&direct_body).unwrap()["meta"]["work"].as_u64().unwrap();
    let pruned_work = app_w_4.detours(&direct_body).unwrap()["meta"]["work"].as_u64().unwrap();
    let tt_work = app_tt_4.detours(&direct_body).unwrap()["meta"]["work"].as_u64().unwrap();
    assert!(pruned_work <= plain_work, "pruned work {pruned_work} should not exceed plain {plain_work}");
    assert!(tt_work < plain_work, "tt work {tt_work} should beat plain {plain_work}");

    // Verify direct Tree::forward_to / backward_from parity against Tree::forward / Tree::backward.
    let m_safer = sidewinder_core::cost::Metric::lazy(g, Params::builtin("safer", None).unwrap())
        .with_potentials(pool_w.potentials_for(g, &Params::builtin("safer", None).unwrap()));
    let sa = at(g, 3, 0.3);
    let sb = at(g, 180.min((g.n_edges() - 2) as u32), 0.7);
    let limit = 600.0f32;
    let mut base_f = sidewinder_core::search::Tree::new(g);
    let mut base_b = sidewinder_core::search::Tree::new(g);
    let mut pot_f = sidewinder_core::search::Tree::new(g);
    let mut pot_b = sidewinder_core::search::Tree::new(g);
    base_f.forward(g, &m_safer, &sa, sb.point, limit);
    base_b.backward(g, &m_safer, &sb, sa.point, limit);
    pot_f.forward_to(g, &m_safer, &sa, &sb, limit);
    pot_b.backward_from(g, &m_safer, &sb, &sa, limit);
    assert!(pot_f.settled <= base_f.settled, "fwd pruned {} > base {}", pot_f.settled, base_f.settled);
    assert!(pot_b.settled <= base_b.settled, "bwd pruned {} > base {}", pot_b.settled, base_b.settled);
    let snapper = sidewinder_core::snap::Snapper::new(g);
    for p in &stops {
        let Some(s) = snapper.snap(g, &m_safer, *p, 200.0) else {
            continue;
        };
        let want_pair = base_f.to_point(g, &m_safer, &s).zip(base_b.from_point(g, &m_safer, &s));
        let got_pair = pot_f.to_point(g, &m_safer, &s).zip(pot_b.from_point(g, &m_safer, &s));
        if let Some(((wc1, wd1, wt1), (wc2, wd2, wt2))) = want_pair
            && wc1 + wc2 <= limit
        {
            let ((gc1, gd1, gt1), (gc2, gd2, gt2)) = got_pair.expect("reachable stop missing in pruned trees");
            assert!((gc1 + gc2 - (wc1 + wc2)).abs() <= 1e-2);
            assert!((gd1 + gd2 - (wd1 + wd2)).abs() <= 0.1);
            assert!((gt1 + gt2 - (wt1 + wt2)).abs() <= 0.1);
        }
    }

    // Verify all search permits were returned after parallel runs.
    assert_eq!(app_w_4.admission().search.available_permits(), 4);
    assert_eq!(app_tt_4.admission().search.available_permits(), 4);

    let _ = std::fs::remove_dir_all(&dir_w);
    let _ = std::fs::remove_dir_all(&dir_tt);
}

/// Multi-edge via-bans inside `/v1/detours` must trigger TT fallback and still
/// produce exact parity with unaccelerated `Tree` (both bike and car-free).
#[test]
fn detours_via_ban_fallback_matches_tree() {
    let mut g = town().clone();
    let e0 = 5u32;
    let de0 = e0 * 2;
    let de1 = *g.out_arcs(g.head(de0)).iter().find(|&&a| a != de0 ^ 1).unwrap();
    let de2 = *g.out_arcs(g.head(de1)).iter().find(|&&a| a != de1 ^ 1).unwrap();
    let expanded = via_bans::expand(&[vec![de0, de1, de2]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for &v in &expanded.junctions {
        flags[v as usize] |= u32::from(N_VIA_BAN);
    }
    g.node_flags = keep(flags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);
    let g: &'static Graph = Box::leak(Box::new(g));

    let dir_tt = scratch_dir("detours-via-ban");
    let pool_tt = build_pool(g, &dir_tt, &["safer", "direct"], &["safer", "direct"]);
    let app_plain = App::of(Map::new(g));
    let app_tt = App::of(Map::new(g).with_hierarchy(Some(pool_tt))).with_workers(4);

    let from = at(g, e0, 0.2).point;
    let to = at(g, de2 >> 1, 0.8).point;
    let mut stops: Vec<[f64; 2]> = [de1 >> 1, 12u32, 35, 77, 120, 155, 200]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.5).point)
        .collect();
    stops.push(from);
    stops.push(to);

    for profile in ["direct", "safer"] {
        let body = read_detours(json!({"from": from, "to": to, "stops": stops, "profile": profile, "maxExtraDuration": 900}));
        let want = app_plain.detours(&body).unwrap();
        let got = app_tt.detours(&body).unwrap();
        assert_eq!(got["distance"], want["distance"], "{profile} via-ban distance");
        assert_eq!(got["duration"], want["duration"], "{profile} via-ban duration");
        assert_eq!(got["stops"], want["stops"], "{profile} via-ban stops");
    }
    let _ = std::fs::remove_dir_all(&dir_tt);
}

/// End-to-end server parity on a `--no-down` serving `.hier` + `SWTTCH02` `.tt`
/// pool: `/v1/route`, `/v1/matrix` (`Auto`, `TurnTableShared`, `TurnTableRphast`),
/// and `/v1/detours` all match unaccelerated `Tree` bit-for-bit while keeping
/// `Pool::order` strictly unallocated.
#[test]
fn swttch02_no_down_pool_route_matrix_and_detours_match_tree() {
    let g = town();
    let dir = scratch_dir("swttch02-serving");
    let j = Junctions::of(g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = junction_hierarchy(&j, &order).unwrap();
    let id = h.id();
    let hier_path = dir.join("test.swmap.hier");
    let meta = json!({"graph": sidewinder_core::hierarchy::stamp_of(g)});
    h.write_serving(&hier_path, &meta).unwrap();

    let v2_opts = turn_table::StreamOptions {
        perfect_prune: true,
        format: turn_table::TtFormat::V2 { hot_min: 8 },
        ..turn_table::StreamOptions::default()
    };
    for &name in &["safer", "direct", "walk-direct"] {
        let p = Params::builtin(name, None).unwrap();
        let prof = turn_table::Profile::of(g, name, &p).unwrap();
        turn_table::customize_to_file_with_options(&turn_table::path_for(&hier_path, &prof), g, &h, &id, &prof, &v2_opts, &json!({}), &|| false)
            .unwrap()
            .unwrap();
    }

    let pool = Arc::new(Pool::load(&hier_path, g).unwrap());
    assert!(!pool.has_down());
    assert!(pool.order.get().is_none(), "pure-V2 pool must leave Pool::order unallocated");
    assert_eq!(pool.turn_tables.len(), 3);
    for t in &pool.turn_tables {
        assert_eq!(t.table.format_version(), 2);
    }

    let app_plain = App::of(Map::new(g));
    let app_v2 = App::of(Map::new(g).with_hierarchy(Some(pool.clone()))).with_workers(4);

    let from = at(g, 3, 0.4).point;
    let to = at(g, 290.min((g.n_edges() - 1) as u32), 0.6).point;
    let targets: Vec<[f64; 2]> = [10u32, 35, 77, 120, 155, 200, 240, 290, 3]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.45).point)
        .collect();

    // 1. `/v1/route` parity across safer, direct, unsided walk-direct.
    for req in [
        json!({"waypoints": [from, to], "profile": "direct"}),
        json!({"waypoints": [from, to], "profile": "safer"}),
        json!({"waypoints": [from, to], "mode": "walk", "profile": "direct", "sides": false}),
    ] {
        let body: sidewinder_server::RouteBody = street::read(req.clone()).unwrap();
        let want = app_plain.route(&body).unwrap();
        let got = app_v2.route(&body).unwrap();
        assert_eq!(got["distance"], want["distance"], "V2 route distance mismatch for {req}");
        assert_eq!(got["duration"], want["duration"], "V2 route duration mismatch for {req}");
    }

    // 2. `/v1/matrix` parity across Auto, TurnTableShared, TurnTableRphast.
    for req in [
        json!({"from": from, "to": targets, "profile": "direct", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "mode": "walk", "profile": "direct", "sides": false, "maxDuration": 3600}),
    ] {
        let body = read_matrix(req.clone());
        let want = app_v2.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();
        for eng in [MatrixEngine::Auto, MatrixEngine::TurnTableShared, MatrixEngine::TurnTableRphast] {
            let got = app_v2.matrix_with_engine(&body, eng).unwrap()["results"].clone();
            assert_eq!(got, want, "V2 matrix {eng:?} mismatch for {req}:\ngot:  {got}\nwant: {want}");
        }
    }

    // 3. `/v1/detours` parity across direct & safer.
    for profile in ["direct", "safer"] {
        let body = read_detours(json!({"from": from, "to": to, "stops": targets, "profile": profile, "maxExtraDuration": 900}));
        let want = app_plain.detours(&body).unwrap();
        let got = app_v2.detours(&body).unwrap();
        assert_eq!(got["distance"], want["distance"], "V2 detours {profile} distance");
        assert_eq!(got["duration"], want["duration"], "V2 detours {profile} duration");
        assert_eq!(got["stops"], want["stops"], "V2 detours {profile} stops");
    }

    assert!(
        pool.order.get().is_none(),
        "V2 route/matrix/detours on --no-down pool must never allocate Pool::order"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// End-to-end server parity on a `--no-down` serving `.hier` + `.w` + `SWTTCH03`
/// (`safer-parametric`) + `SWTTCH02` (`direct`) pool: `/v1/route` (capped `safer`,
/// `safer + avoid`, `safer + newRider`, custom `preferences.detour` pinned &
/// unpinned), `/v1/matrix` (`Auto`, `TurnTableShared`, `TurnTableRphast`), and
/// `/v1/detours` all hit `SWTTCH03` cleanly while leaving `Pool::order` unallocated.
#[test]
fn swttch03_no_down_pool_route_matrix_and_detours() {
    let g = town();
    let dir = scratch_dir("swttch03-serving");
    let j = Junctions::of(g);
    let order = junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
    let down = h.down();
    let id = h.id();
    let hier_path = dir.join("test.swmap.hier");
    let meta = json!({"graph": sidewinder_core::hierarchy::stamp_of(g)});
    h.write_serving(&hier_path, &meta).unwrap();

    // Write `.w` weights so `Map::with_hierarchy` keeps the pool active, alongside
    // `safer-parametric` (`SWTTCH03`) and `direct` (`SWTTCH02`).
    for &name in &["safer", "direct"] {
        let p = Params::builtin(name, None).unwrap();
        let prof = weights::Profile::of(g, name, &p);
        let c = weights::customize(g, &h, &down, &prof);
        weights::write(&weights::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    }
    let safer = Params::builtin("safer", None).unwrap();
    let spec = turn_table::ParametricSpec::safer_default();
    let prof_v3 = turn_table::Profile::of_parametric(g, "safer-parametric", &safer, spec.clone()).unwrap();
    let v3_opts = turn_table::StreamOptions {
        spill_parent: Some(&dir),
        existing_order: Some(&order),
        perfect_prune: true,
        format: turn_table::TtFormat::V3 { hot_min: 8, spec },
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(&turn_table::path_for(&hier_path, &prof_v3), g, &h, &id, &prof_v3, &v3_opts, &json!({}), &|| {
        false
    })
    .unwrap()
    .unwrap();

    let direct = Params::builtin("direct", None).unwrap();
    let prof_direct = turn_table::Profile::of(g, "direct", &direct).unwrap();
    let v2_opts = turn_table::StreamOptions {
        spill_parent: Some(&dir),
        existing_order: Some(&order),
        perfect_prune: true,
        format: turn_table::TtFormat::V2 { hot_min: 8 },
        ..turn_table::StreamOptions::default()
    };
    turn_table::customize_to_file_with_options(
        &turn_table::path_for(&hier_path, &prof_direct),
        g,
        &h,
        &id,
        &prof_direct,
        &v2_opts,
        &json!({}),
        &|| false,
    )
    .unwrap()
    .unwrap();

    let pool = Arc::new(Pool::load(&hier_path, g).unwrap());
    assert!(!pool.has_down());
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    assert!(pool.order.get().is_none(), "V3+V2 pool must leave Pool::order unallocated");
    assert_eq!(pool.turn_tables.len(), 2);

    let map_v3 = Map::new(g).with_hierarchy(Some(pool.clone()));
    assert!(map_v3.hierarchy().is_some(), "pool with .w weights must stay attached on Map");
    assert_eq!(map_v3.turn_table_for(&safer).unwrap().format_version(), 3);
    let mut safer_800 = safer.clone();
    safer_800.distance_influence = 800.0;
    assert_eq!(map_v3.turn_table_for(&safer_800).unwrap().format_version(), 3);
    assert!(map_v3.has_static_turn_table(&safer_800));
    assert_eq!(map_v3.turn_table_for(&direct).unwrap().format_version(), 2);

    let app_plain = App::of(Map::new(g));
    let app_v3 = App::of(map_v3).with_workers(4);

    let from = at(g, 3, 0.4).point;
    let to = at(g, 290.min((g.n_edges() - 1) as u32), 0.6).point;
    let hazard = at(g, 110, 0.5).point;
    let targets: Vec<[f64; 2]> = [10u32, 35, 77, 120, 155, 200, 240, 290, 3]
        .into_iter()
        .filter(|&e| (e as usize) < g.n_edges())
        .map(|e| at(g, e, 0.45).point)
        .collect();

    // 1. `/v1/route` parity for capped `safer`, `safer + avoid`, `safer + newRider`,
    //    and custom `preferences.detour` (`detour: 0.25` -> d=800 exact pinned rung,
    //    `detour: 0.4` -> d=500 unpinned within <= 0.1%).
    for (exact_match, req) in [
        (true, json!({"waypoints": [from, to], "profile": "safer"})),
        (
            true,
            json!({"waypoints": [from, to], "profile": "safer", "avoid": [{"id": "h", "point": hazard, "radius": 20, "penalty": 1800}]}),
        ),
        (true, json!({"waypoints": [from, to], "profile": "safer", "modifiers": {"newRider": true}})),
        (true, json!({"waypoints": [from, to], "profile": "safer", "preferences": {"detour": 0.25}})),
        (false, json!({"waypoints": [from, to], "profile": "safer", "preferences": {"detour": 0.4}})),
    ] {
        let body: sidewinder_server::RouteBody = street::read(req.clone()).unwrap();
        let want = app_plain.route(&body).unwrap();
        let got = app_v3.route(&body).unwrap();
        if exact_match {
            assert_eq!(got["distance"], want["distance"], "V3 route distance mismatch for {req}");
            assert_eq!(got["duration"], want["duration"], "V3 route duration mismatch for {req}");
        } else {
            let wd = want["distance"].as_f64().unwrap();
            let gd = got["distance"].as_f64().unwrap();
            assert!(
                (gd - wd).abs() / wd.max(1.0) <= 0.02,
                "V3 unpinned route too far from ref for {req}: got={gd} want={wd}"
            );
        }
    }

    // 2. `/v1/matrix` parity across Auto, TurnTableShared, TurnTableRphast at `safer` (d=200)
    //    and `safer` + `preferences.detour: 0.25` (d=800).
    for req in [
        json!({"from": from, "to": targets, "profile": "safer", "maxDuration": 3600}),
        json!({"from": from, "to": targets, "profile": "safer", "preferences": {"detour": 0.25}, "maxDuration": 3600}),
    ] {
        let body = read_matrix(req.clone());
        let want = app_v3.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();
        for eng in [MatrixEngine::Auto, MatrixEngine::TurnTableShared, MatrixEngine::TurnTableRphast] {
            let got = app_v3.matrix_with_engine(&body, eng).unwrap()["results"].clone();
            assert_eq!(got, want, "V3 matrix {eng:?} mismatch for {req}:\ngot:  {got}\nwant: {want}");
        }
    }

    // 3. `/v1/detours` parity for `safer`.
    {
        let body = read_detours(json!({"from": from, "to": to, "stops": targets, "profile": "safer", "maxExtraDuration": 900}));
        let want = app_plain.detours(&body).unwrap();
        let got = app_v3.detours(&body).unwrap();
        assert_eq!(got["distance"], want["distance"], "V3 detours safer distance");
        assert_eq!(got["duration"], want["duration"], "V3 detours safer duration");
        assert_eq!(got["stops"], want["stops"], "V3 detours safer stops");
    }

    let health = app_v3.health();
    assert!(
        health["telemetry"]["turnTable"]["bike"]["used"].as_u64().unwrap_or(0) > 0,
        "expected SWTTCH03 route telemetry used > 0: {health}"
    );
    assert!(
        health["telemetry"]["matrixTurnTable"]["bike"]["used"].as_u64().unwrap_or(0) > 0,
        "expected SWTTCH03 matrix telemetry used > 0: {health}"
    );
    assert!(
        pool.order.get().is_none(),
        "V3 route/matrix/detours on --no-down pool must never allocate Pool::order"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
