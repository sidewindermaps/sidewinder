//! End-to-end `/v1/matrix` parity tests across `Tree`, `SWWGHT04` CCH-guided A*,
//! `SWTTCH01` shared-forward-climb, `SWTTCH01` Turn-Table RPHAST, and `Auto` (#276).
use sidewinder_core::test_support as support;
#[path = "support/town.rs"]
mod town;

use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph::{self, Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::kinds::{N_PRIVATE_BIKE, N_VIA_BAN};
use sidewinder_core::rider_ends::{RIDER_BIKE, RiderWay};
use sidewinder_core::search::SearchControl;
use sidewinder_core::via_bans;
use sidewinder_server::{App, Map, MatrixBody, MatrixEngine, street};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use support::at;
use town::town;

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
    let app_w_4 = App::of(Map::new(g).with_hierarchy(Some(pool_w))).with_workers(4);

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
    flags[g.edge_from[priv_e as usize] as usize] |= u32::from(N_PRIVATE_BIKE);
    g.node_flags = keep(flags);
    g.via_states = keep(expanded.states);
    g.via_turns = keep(expanded.turns);
    g.via_back = keep(expanded.back);
    g.via_clones = keep(expanded.clones);

    let mut ways = g.ways.to_vec();
    let priv_way = g.edge_way[priv_e as usize];
    ways[priv_way as usize].flags = 0;
    ways[priv_way as usize].foot = 0;
    g.ways = keep(ways);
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
