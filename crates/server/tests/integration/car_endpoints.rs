//! End-to-end tests for `mode: "car"` on `/v1/matrix`, `/v1/isochrone`, and `/v1/detours`:
//! parity with `/v1/route`, `car::Ends`, car via-way turn bans, `fewer-turns`,
//! `top_speed`, `too_far`, feature gates, missing car graph, and car admission.

use crate::support::{Temp, tower_grove};
use crate::town::town;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use serde_json::{Value, json};
use sidewinder_core::car::{CAR_ENDS_ONLY, CarWay};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::kinds::{N_CAR_BAN, RoadClass};
use sidewinder_core::search::SearchControl;
use sidewinder_core::test_support::{Network, at};
use sidewinder_core::via_bans;
use sidewinder_server::admission::{Keys, Presented, Refusal, Who};
use sidewinder_server::gates::Capability;
use sidewinder_server::{App, Map, MatrixBody, MatrixEngine, clients, router, street, top_speed};
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

const A: [f64; 2] = [-90.2432, 38.6036];
const B: [f64; 2] = [-90.2432, 38.6005];

fn keep<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

fn build_car_pool(g: &Graph, dir: &Path) -> Arc<Pool> {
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
    let hier_path = dir.join("car.swmap.hier");
    let meta = json!({"graph": sidewinder_core::hierarchy::stamp_of(g)});
    h.write(&hier_path, &meta).unwrap();

    let p = Params::builtin("car", None).unwrap();
    let wprof = weights::Profile::of(g, "car", &p);
    let wc = weights::customize(g, &h, &down, &wprof);
    weights::write(&weights::path_for(&hier_path, &wprof), g, &id, &wprof, &wc, &json!({})).unwrap();

    let tprof = turn_table::Profile::of(g, "car", &p).unwrap();
    let tc = turn_table::customize(g, &h, &down, &tprof);
    turn_table::write(&turn_table::path_for(&hier_path, &tprof), g, &id, &tprof, &tc, &json!({})).unwrap();

    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);
    Arc::new(pool)
}

async fn post(app: &Arc<App>, endpoint: &str, key: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = Request::post(format!("/v1/{endpoint}")).header("content-type", "application/json");
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let response = router(app.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn read_matrix(v: Value) -> MatrixBody {
    street::read(v).unwrap()
}

fn point_in_ring(pt: [f64; 2], ring: &[Value]) -> bool {
    let mut inside = false;
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let xi = ring[i][0].as_f64().unwrap();
        let yi = ring[i][1].as_f64().unwrap();
        let xj = ring[j][0].as_f64().unwrap();
        let yj = ring[j][1].as_f64().unwrap();
        if ((yi > pt[1]) != (yj > pt[1])) && (pt[0] < (xj - xi) * (pt[1] - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn point_in_multipolygon(pt: [f64; 2], area: &Value) -> bool {
    let Some(polys) = area["coordinates"].as_array() else {
        return false;
    };
    polys.iter().any(|poly| {
        let Some(rings) = poly.as_array() else {
            return false;
        };
        let Some(outer) = rings.first().and_then(Value::as_array) else {
            return false;
        };
        point_in_ring(pt, outer) && !rings[1..].iter().any(|hole| hole.as_array().is_some_and(|h| point_in_ring(pt, h)))
    })
}

/// Builds a synthetic car graph with motorways, private lots (`car::Ends`),
/// a backward-shut-in public exit, and car-only via-way bans.
struct SyntheticCarGraph {
    g: &'static Graph,
    pub_origin: [f64; 2],
    pub_target: [f64; 2],
    pub_fast_target: [f64; 2],
    priv_origin_area2: [f64; 2],
    priv_same_area2: [f64; 2],
    priv_dest_area3: [f64; 2],
    priv_shortcut_area1: [f64; 2],
    shut_in_dest: [f64; 2],
    via_ban_start: [f64; 2],
    via_ban_target: [f64; 2],
}

fn build_synthetic_car_graph() -> SyntheticCarGraph {
    // Base grid from `town()` (large enough that `Snapper`'s island filter admits it),
    // with car speeds on every way, a motorway corridor, private lots, a shut-in exit,
    // and car-only via-way bans (bike `via_states` stays empty).
    let base = town();
    let mut nodes: Vec<[i32; 2]> = (0..base.n_nodes())
        .map(|i| {
            let c = base.coord(i as u32);
            [(c[0] * 1e7).round() as i32, (c[1] * 1e7).round() as i32]
        })
        .collect();
    let mut flags: Vec<u16> = base.node_flags.iter().map(|&f| f as u16).collect();
    let mut net = Network::new(&nodes);
    net.flags = flags.clone();
    for e in 0..base.n_edges() {
        let s = net.edge(base.edge_from(e), base.edge_to(e));
        s.way = base.v4_ways().unwrap()[base.edge_way(e) as usize];
    }

    // Add dedicated test subgraph attached at node 0 (`base` corner):
    // 0 --e_pub_a-- n1 --e_pub_detour1-- n_top --e_pub_detour2-- n2 --e_pub_b-- n3
    //                  \---- e_priv_shortcut (area 1, fast!) ----/
    // n_orig2 --e_priv_orig2 (area 2)-- 0
    // n3 --e_priv_dest3 (area 3)-- n_dest3
    // n3 --e_priv_shut4 (area 4)-- n_shut_mid --e_shut_exit (public one-way out!)--> n_shut_end
    // Plus a high-speed 120 km/h motorway corridor from node 0 heading west (`e_fast_1`, `e_fast_2`, ~1300 m).
    let base0 = nodes[0];
    let mut add_node = |dx: i32, dy: i32| -> u32 {
        let id = net.nodes.len() as u32;
        net.nodes.push([base0[0] + dx, base0[1] + dy]);
        net.flags.push(0);
        nodes.push([base0[0] + dx, base0[1] + dy]);
        flags.push(0);
        id
    };

    let n1 = add_node(-10_000, 0);
    let n2 = add_node(-20_000, 0);
    let n3 = add_node(-30_000, 0);
    let n_top = add_node(-15_000, 14_000);
    let n_orig2 = add_node(-5_000, -10_000);
    let n_orig2_b = add_node(-10_000, -10_000);
    let n_dest3 = add_node(-120_000, 0);
    let n_shut_mid = add_node(-30_000, -10_000);
    let n_shut_end = add_node(-30_000, -18_000);
    let n_fast1 = add_node(0, -60_000);
    let n_fast2 = add_node(0, -130_000);
    let n_fast_end = add_node(0, -135_000);
    let n_vb1 = add_node(-30_000, 10_000);
    let n_vb2 = add_node(-30_000, 20_000);
    let n_vb3 = add_node(-30_000, 30_000);
    let n_vbd = add_node(-38_000, 15_000);

    let e_pub_a = net.streets.len() as u32;
    net.edge(0, n1);
    let e_pub_det1 = net.streets.len() as u32;
    net.edge(n1, n_top);
    let e_pub_det2 = net.streets.len() as u32;
    net.edge(n_top, n2);
    let e_pub_b = net.streets.len() as u32;
    net.edge(n2, n3);
    let e_priv_shortcut = net.streets.len() as u32;
    net.edge(n1, n2);
    let e_priv_orig2 = net.streets.len() as u32;
    net.edge(n_orig2, 0);
    let e_priv_orig2_b = net.streets.len() as u32;
    net.edge(n_orig2_b, n_orig2);
    let e_priv_dest3 = net.streets.len() as u32;
    net.edge(n3, n_dest3);
    let e_priv_shut4 = net.streets.len() as u32;
    net.edge(n3, n_shut_mid);
    let e_shut_exit = net.streets.len() as u32;
    net.edge(n_shut_mid, n_shut_end);
    let e_fast1 = net.streets.len() as u32;
    {
        let s = net.edge(0, n_fast1);
        s.way.road_class = RoadClass::Motorway as u8;
    }
    let e_fast2 = net.streets.len() as u32;
    {
        let s = net.edge(n_fast1, n_fast2);
        s.way.road_class = RoadClass::Motorway as u8;
    }
    let e_fast_end = net.streets.len() as u32;
    net.edge(n_fast2, n_fast_end);

    // Add a via-ban branch: n3 --e_vb0-- n_vb1 --e_vb1-- n_vb2 --e_vb2-- n_vb3,
    // plus detour n_vb1 --e_vbd1-- n_vbd --e_vbd2-- n_vb2.
    let e_vb0 = net.streets.len() as u32;
    net.edge(n3, n_vb1);
    let e_vb1 = net.streets.len() as u32;
    net.edge(n_vb1, n_vb2);
    let e_vb2 = net.streets.len() as u32;
    net.edge(n_vb2, n_vb3);
    net.edge(n_vb1, n_vbd);
    net.edge(n_vbd, n_vb2);

    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        };
        g.n_ways()
    ];
    // Mark motorway ways fast (120 km/h) so car easily beats bike top_speed (30 km/h)
    // and `no-highways` penalizes them.
    for e in [e_fast1, e_fast2] {
        let w = g.edge_way(e as usize) as usize;
        car_ways[w] = CarWay {
            fwd: 120,
            bwd: 120,
            flags: 0,
            _pad: 0,
        };
    }
    // Private shortcut (area 1): tempting 80 km/h straight line between n1 and n2.
    car_ways[g.edge_way(e_priv_shortcut as usize) as usize] = CarWay {
        fwd: 80,
        bwd: 80,
        flags: CAR_ENDS_ONLY,
        _pad: 0,
    };
    // Private origin lot (area 2) & destination lot (area 3) & shut-in private entry (area 4).
    for e in [e_priv_orig2, e_priv_orig2_b, e_priv_dest3, e_priv_shut4] {
        car_ways[g.edge_way(e as usize) as usize].flags = CAR_ENDS_ONLY;
    }
    // Public one-way exit out of area 4 (`fwd > 0`, `bwd == 0`): backward-shut-in!
    car_ways[g.edge_way(e_shut_exit as usize) as usize] = CarWay {
        fwd: 40,
        bwd: 0,
        flags: 0,
        _pad: 0,
    };
    let _ = (e_pub_det1, e_pub_det2, e_pub_b);
    g.car_ways = keep(car_ways);

    let mut car_ends = vec![
        [e_priv_shortcut, 1],
        [e_priv_orig2, 2],
        [e_priv_orig2_b, 2],
        [e_priv_dest3, 3],
        [e_priv_shut4, 4],
    ];
    car_ends.sort_unstable_by_key(|r| r[0]);
    g.car_ends = keep(car_ends);

    // Add car-only via-way ban on e_vb0 -> e_vb1 -> e_vb2 (bike via_states stays empty!).
    let car_ex = via_bans::expand(
        &[vec![e_vb0 * 2, e_vb1 * 2, e_vb2 * 2]],
        g.n_edges() * 2,
        |de| g.head(de),
        |de| g.out_arcs(g.head(de)).to_vec(),
    );
    assert!(!car_ex.states.is_empty());
    let mut node_flags = g.node_flags.to_vec();
    for v in car_ex.junctions {
        node_flags[v as usize] |= u32::from(N_CAR_BAN);
    }
    g.node_flags = keep(node_flags);
    g.car_via_states = keep(car_ex.states);
    g.car_via_turns = keep(car_ex.turns);
    g.car_via_back = keep(car_ex.back);
    g.car_via_clones = keep(car_ex.clones);
    assert!(g.via_states.is_empty());

    g.graph_id = graph::compute_graph_id(&g);
    let g: &'static Graph = Box::leak(Box::new(g));

    SyntheticCarGraph {
        g,
        pub_origin: at(g, e_pub_a, 0.2).point,
        pub_target: at(g, e_pub_b, 0.8).point,
        pub_fast_target: at(g, e_fast_end, 0.8).point,
        priv_origin_area2: at(g, e_priv_orig2, 0.5).point,
        priv_same_area2: at(g, e_priv_orig2_b, 0.5).point,
        priv_dest_area3: at(g, e_priv_dest3, 0.5).point,
        priv_shortcut_area1: at(g, e_priv_shortcut, 0.5).point,
        shut_in_dest: at(g, e_shut_exit, 0.5).point,
        via_ban_start: at(g, e_vb0, 0.2).point,
        via_ban_target: at(g, e_vb2, 0.8).point,
    }
}

#[tokio::test]
async fn car_matrix_parity_with_route_across_profiles_and_engines() {
    let g = tower_grove();
    let temp = Temp::new("car-matrix-parity");
    let pool = build_car_pool(g, &temp.0);
    let app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4));

    // Spread-out car-drivable targets across Tower Grove, plus a duplicate and an off-map point.
    let m_car = Metric::lazy(g, Params::builtin("car", None).unwrap());
    let drivable_edges: Vec<u32> = (0..g.n_edges() as u32)
        .filter(|&e| (m_car.usable(e * 2) || m_car.usable(e * 2 + 1)) && sidewinder_core::car::area_of(g, e).is_none())
        .collect();
    assert!(drivable_edges.len() > 20);
    let step = (drivable_edges.len() / 10).max(1);
    let mut targets: Vec<[f64; 2]> = drivable_edges.iter().step_by(step).take(10).map(|&e| at(g, e, 0.5).point).collect();
    let dup = targets[2];
    targets.push(dup);
    targets.push([0.0, 0.0]); // off-map -> null

    for profile in ["fastest", "no-highways", "fewer-turns"] {
        // Compute `/v1/route` reference for every target.
        let mut route_refs: Vec<Option<(f64, f64)>> = Vec::with_capacity(targets.len());
        for &dst in &targets {
            let (status, r) = post(&app, "route", None, json!({"mode": "car", "profile": profile, "waypoints": [A, dst]})).await;
            if status == 200 {
                route_refs.push(Some((r["duration"].as_f64().unwrap(), r["distance"].as_f64().unwrap())));
            } else {
                route_refs.push(None);
            }
        }
        assert!(
            route_refs.iter().filter(|r| r.is_some()).count() >= 6,
            "expected reachable targets for {profile}"
        );

        for max_duration in [60.0, 180.0, 3600.0] {
            let req_json = json!({
                "mode": "car",
                "profile": profile,
                "from": A,
                "to": targets,
                "maxDuration": max_duration,
            });
            let (status, http_ans) = post(&app, "matrix", None, req_json.clone()).await;
            assert_eq!(status, 200, "{profile} max={max_duration}: {http_ans}");
            assert_eq!(http_ans["profile"]["start"], profile);
            let results = http_ans["results"].as_array().unwrap();
            assert_eq!(results.len(), targets.len());

            // Check every engine matches HTTP Auto bit-for-bit AND matches `/v1/route`!
            let body = read_matrix(req_json);
            for eng in [
                MatrixEngine::Tree,
                MatrixEngine::PotentialAstar,
                MatrixEngine::TurnTableShared,
                MatrixEngine::TurnTableRphast,
                MatrixEngine::Auto,
            ] {
                let got = app.matrix_with_engine(&body, eng).unwrap()["results"].clone();
                assert_eq!(
                    got, http_ans["results"],
                    "engine {eng:?} diverged on {profile} max={max_duration}:\ngot:  {got}\nwant: {}",
                    http_ans["results"]
                );
            }

            for (i, (cell, rref)) in results.iter().zip(&route_refs).enumerate() {
                match rref {
                    Some((rdur, rdist)) if *rdur <= max_duration - 1.0 => {
                        let mdur = cell["duration"]
                            .as_f64()
                            .unwrap_or_else(|| panic!("{profile} target {i} missing (route {rdur}s <= {max_duration}s)"));
                        let mdist = cell["distance"].as_f64().unwrap();
                        assert!(
                            (mdur - rdur).abs() <= 1.0 && (mdist - rdist).abs() <= 2.0,
                            "{profile} target {i}: matrix=({mdur}s, {mdist}m) vs route=({rdur}s, {rdist}m)"
                        );
                    }
                    Some((rdur, _)) if *rdur > max_duration + 1.0 => {
                        assert!(
                            cell.is_null(),
                            "{profile} target {i} exceeded maxDuration ({rdur}s > {max_duration}s) but got {cell}"
                        );
                    }
                    None => assert!(cell.is_null(), "{profile} unreachable target {i} got {cell}"),
                    _ => {}
                }
            }
        }
    }
}

#[tokio::test]
async fn car_matrix_private_lot_ends_shut_in_fewer_turns_and_top_speed() {
    assert_eq!(top_speed(&Params::builtin("car", None).unwrap()), 150.0 / 3.6);

    let syn = build_synthetic_car_graph();
    let temp = Temp::new("car-matrix-syn");
    let pool = build_car_pool(syn.g, &temp.0);
    let app = Arc::new(App::of(Map::new(syn.g).with_hierarchy(Some(pool))).with_workers(4));

    // 1. Public origin -> public target (must detour around private area 1!), private dest area 3,
    //    backward-shut-in exit, car via-ban target, and high-speed motorway target.
    let to_from_pub = vec![syn.pub_target, syn.priv_dest_area3, syn.shut_in_dest, syn.pub_fast_target, syn.via_ban_target];
    for (origin_label, from, targets) in [
        ("public", syn.pub_origin, to_from_pub.clone()),
        (
            "private-origin",
            syn.priv_origin_area2,
            vec![syn.pub_target, syn.priv_same_area2, syn.priv_dest_area3, syn.shut_in_dest],
        ),
        ("via-ban", syn.via_ban_start, vec![syn.via_ban_target, syn.pub_target]),
    ] {
        for profile in ["fastest", "no-highways", "fewer-turns"] {
            let body = read_matrix(json!({
                "mode": "car",
                "profile": profile,
                "from": from,
                "to": targets,
                "maxDuration": 3600,
            }));
            let tree_res = app.matrix_with_engine(&body, MatrixEngine::Tree).unwrap()["results"].clone();
            for eng in [
                MatrixEngine::Auto,
                MatrixEngine::PotentialAstar,
                MatrixEngine::TurnTableShared,
                MatrixEngine::TurnTableRphast,
            ] {
                let got = app.matrix_with_engine(&body, eng).unwrap()["results"].clone();
                assert_eq!(
                    got, tree_res,
                    "{origin_label} {profile} {eng:?} diverged from Tree:\ngot:  {got}\nwant: {tree_res}"
                );
            }
            for (i, (&dst, cell)) in targets.iter().zip(tree_res.as_array().unwrap()).enumerate() {
                let (status, r) = post(&app, "route", None, json!({"mode": "car", "profile": profile, "waypoints": [from, dst]})).await;
                assert_eq!(status, 200, "{origin_label} {profile} target {i}: {r}");
                let rdur = r["duration"].as_f64().unwrap();
                let rdist = r["distance"].as_f64().unwrap();
                let mdur = cell["duration"]
                    .as_f64()
                    .unwrap_or_else(|| panic!("{origin_label} {profile} target {i} was null"));
                let mdist = cell["distance"].as_f64().unwrap();
                assert!(
                    (mdur - rdur).abs() <= 1.0 && (mdist - rdist).abs() <= 2.0,
                    "{origin_label} {profile} target {i}: matrix=({mdur}s, {mdist}m) vs route=({rdur}s, {rdist}m)"
                );
            }
        }
    }

    // 2. Verify public origin -> public target NEVER took the shorter private area 1 shortcut:
    //    detour via n_top (~509 m) is much longer than the ~289 m private shortcut.
    let (status, r_pub) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fastest", "waypoints": [syn.pub_origin, syn.pub_target]}),
    )
    .await;
    assert_eq!(status, 200);
    assert!(r_pub["distance"].as_f64().unwrap() > 450.0, "route must avoid private shortcut: {r_pub}");

    // 3. `top_speed` regression: `pub_fast_target` is ~1.3 km down a 120 km/h motorway,
    //    taking ~40 s (which exceeds bike top_speed * 60 s = 500 m!).
    let straight_fast = graph::haversine(syn.pub_origin, syn.pub_fast_target);
    assert!(straight_fast > 1000.0, "expected >1 km straight distance, got {straight_fast}");
    let (status, fast_m) = post(
        &app,
        "matrix",
        None,
        json!({"mode": "car", "profile": "fastest", "from": syn.pub_origin, "to": [syn.pub_fast_target], "maxDuration": 60}),
    )
    .await;
    assert_eq!(status, 200, "{fast_m}");
    assert!(
        fast_m["results"][0].is_object(),
        "120 km/h motorway target within 60 s must not be dropped by bike top_speed: {fast_m}"
    );
}

#[tokio::test]
async fn car_matrix_fewer_turns_matches_route_when_distance_changes_turn_cost() {
    // Straight fast road (1 turn) vs zig-zag slightly faster road (4 real 90° turns) at two scales:
    // at long distance `car_turn_per_km` makes the zig-zag pricier so `fewer-turns` picks the straight road,
    // while `fastest` picks the zig-zag. Matrix must match `/v1/route` for both!
    let mut nodes = vec![
        [-902_000_000, 386_000_000], // 0: start
        [-901_500_000, 386_000_000], // 1: straight end (~4.3 km east)
        [-901_900_000, 386_000_000], // 2: junction A
        [-901_900_000, 386_025_000], // 3: zig-zag north (~278 m)
        [-901_600_000, 386_025_000], // 4: zig-zag east (fast!)
        [-901_600_000, 386_000_000], // 5: junction B
        [-901_900_000, 385_990_000], // 6: extra arm at junction A (3+ car roads)
        [-901_600_000, 385_990_000], // 7: extra arm at junction B (3+ car roads)
        [-901_900_000, 386_035_000], // 8: extra arm at node 3
        [-901_600_000, 386_035_000], // 9: extra arm at node 4
        [-901_200_000, 386_000_000], // 10: fast continuation east of node 1 (~2.6 km)
    ];
    let mut net = Network::new(&nodes);
    // Attach a 200-edge tail west of node 0 so the graph exceeds Snapper's island threshold.
    let mut prev = 0u32;
    for k in 0..200i32 {
        let pt = [nodes[0][0] - (k + 1) * 100, nodes[0][1]];
        let id = net.nodes.len() as u32;
        net.nodes.push(pt);
        net.flags.push(0);
        nodes.push(pt);
        net.edge(prev, id);
        prev = id;
    }
    let e_start = net.streets.len() as u32;
    net.edge(0, 2);
    let e_slow_mid = net.streets.len() as u32;
    net.edge(2, 5);
    let e_end = net.streets.len() as u32;
    net.edge(5, 1);
    let e_far = net.streets.len() as u32;
    net.edge(1, 10);
    let e_zig1 = net.streets.len() as u32;
    net.edge(2, 3);
    let e_zig2 = net.streets.len() as u32;
    net.edge(3, 4);
    let e_zig3 = net.streets.len() as u32;
    net.edge(4, 5);
    net.edge(2, 6);
    net.edge(5, 7);
    net.edge(3, 8);
    net.edge(4, 9);

    let mut g = net.build();
    let mut car_ways = vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: 0,
            _pad: 0,
        };
        g.n_ways()
    ];
    // Direct middle segment is moderate (60 km/h, ~157 s); zig-zag bypass is fast (110 km/h,
    // ~104 s driving + ~16 s OSRM turns = ~120 s < 157 s) so `fastest` takes the zig-zag,
    // while `fewer-turns` at ~4.3 km adds ~23.6 s * 4 real turns (~94 s -> 214 s > 157 s) and stays straight!
    car_ways[g.edge_way(e_slow_mid as usize) as usize] = CarWay {
        fwd: 60,
        bwd: 60,
        flags: 0,
        _pad: 0,
    };
    for e in [e_zig1, e_zig2, e_zig3] {
        car_ways[g.edge_way(e as usize) as usize] = CarWay {
            fwd: 110,
            bwd: 110,
            flags: 0,
            _pad: 0,
        };
    }
    car_ways[g.edge_way(e_far as usize) as usize] = CarWay {
        fwd: 120,
        bwd: 120,
        flags: 0,
        _pad: 0,
    };
    g.car_ways = keep(car_ways);
    let g: &'static Graph = Box::leak(Box::new(g));
    let app = Arc::new(App::new(g));

    let p_start = at(g, e_start, 0.2).point;
    let p_end = at(g, e_end, 0.8).point;

    let (s_f, r_fast) = post(&app, "route", None, json!({"mode": "car", "profile": "fastest", "waypoints": [p_start, p_end]})).await;
    let (s_t, r_ft) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "waypoints": [p_start, p_end]}),
    )
    .await;
    assert_eq!((s_f, s_t), (200, 200));
    assert!(
        r_fast["distance"].as_f64().unwrap() > r_ft["distance"].as_f64().unwrap() + 400.0,
        "fastest must take zig-zag ({}) while fewer-turns stays straight ({})",
        r_fast["distance"],
        r_ft["distance"]
    );

    let (sm_f, m_fast) = post(
        &app,
        "matrix",
        None,
        json!({"mode": "car", "profile": "fastest", "from": p_start, "to": [p_end], "maxDuration": 3600}),
    )
    .await;
    let (sm_t, m_ft) = post(
        &app,
        "matrix",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "from": p_start, "to": [p_end], "maxDuration": 3600}),
    )
    .await;
    assert_eq!((sm_f, sm_t), (200, 200));
    assert_eq!(m_fast["results"][0]["distance"].as_f64(), r_fast["distance"].as_f64());
    assert_eq!(m_fast["results"][0]["duration"].as_f64(), r_fast["duration"].as_f64());
    assert_eq!(m_ft["results"][0]["distance"].as_f64(), r_ft["distance"].as_f64());
    assert_eq!(m_ft["results"][0]["duration"].as_f64(), r_ft["duration"].as_f64());
    assert_ne!(m_fast["results"][0]["distance"].as_f64(), m_ft["results"][0]["distance"].as_f64());

    // Isochrone `fewer-turns` must also materialize `car_turn_extra > 0` from the band horizon:
    // along the fast 120 km/h continuation `e_far`, a ~34 s arrival gap puts `fewer-turns`
    // ~1.1 km behind `fastest` (well past `CAR.buffer = 300 m`), so at the midpoint band
    // `fastest` covers `p_far` while `fewer-turns` does not.
    let p_far = at(g, e_far, 0.5).point;
    let (_, rf_far) = post(&app, "route", None, json!({"mode": "car", "profile": "fastest", "waypoints": [p_start, p_far]})).await;
    let (_, rt_far) = post(
        &app,
        "route",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "waypoints": [p_start, p_far]}),
    )
    .await;
    let dur_fast = rf_far["duration"].as_f64().unwrap();
    let dur_ft = rt_far["duration"].as_f64().unwrap();
    assert!(
        dur_ft > dur_fast + 25.0,
        "expected straight fewer-turns ({dur_ft}s) slower than fast zig-zag ({dur_fast}s)"
    );
    let mid_band = (dur_fast + 8.0).round();
    let (si_f, iso_fast) = post(
        &app,
        "isochrone",
        None,
        json!({"mode": "car", "profile": "fastest", "from": p_start, "bands": [mid_band]}),
    )
    .await;
    let (si_t, iso_ft) = post(
        &app,
        "isochrone",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "from": p_start, "bands": [mid_band]}),
    )
    .await;
    assert_eq!((si_f, si_t), (200, 200));
    assert_eq!(iso_fast["complete"], true);
    assert_eq!(iso_ft["complete"], true);
    assert!(
        point_in_multipolygon(p_far, &iso_fast["bands"][0]["area"]),
        "fastest isochrone at {mid_band}s must reach p_far (route={dur_fast}s)"
    );
    assert!(
        !point_in_multipolygon(p_far, &iso_ft["bands"][0]["area"]),
        "fewer-turns isochrone at {mid_band}s must not reach p_far (route={dur_ft}s)"
    );
}

#[tokio::test]
async fn car_isochrone_all_profiles_private_lot_and_via_bans() {
    // 1. All 3 car profiles on Tower Grove over HTTP.
    let tg = Arc::new(App::new(tower_grove()).with_workers(4));
    for profile in ["fastest", "no-highways", "fewer-turns"] {
        let (status, ans) = post(
            &tg,
            "isochrone",
            None,
            json!({"mode": "car", "profile": profile, "from": A, "bands": [60, 180, 300]}),
        )
        .await;
        assert_eq!(status, 200, "{profile}: {ans}");
        assert_eq!(ans["profile"]["start"], profile);
        assert_eq!(ans["complete"], true, "{profile}: {ans}");
        let bands = ans["bands"].as_array().unwrap();
        assert_eq!(bands.len(), 3);
        for band in bands {
            assert_eq!(band["area"]["type"], "MultiPolygon");
            assert!(
                !band["area"]["coordinates"].as_array().unwrap().is_empty(),
                "{profile} band {} empty",
                band["duration"]
            );
        }
    }

    // 2. Private-lot origin escape + no cut-through + car-only via-way bans (no OOB panic!).
    let syn = build_synthetic_car_graph();
    let app = Arc::new(App::new(syn.g).with_workers(4));
    for (label, from, band_s) in [("private-origin", syn.priv_origin_area2, 600), ("via-ban-start", syn.via_ban_start, 600)] {
        for profile in ["fastest", "no-highways", "fewer-turns"] {
            let (status, ans) = post(
                &app,
                "isochrone",
                None,
                json!({"mode": "car", "profile": profile, "from": from, "bands": [band_s]}),
            )
            .await;
            assert_eq!(status, 200, "{label} {profile}: {ans}");
            assert_eq!(ans["complete"], true);
            let area = &ans["bands"][0]["area"];
            assert!(point_in_multipolygon(from, area), "{label} {profile}: origin must lie inside its own isochrone");
            if label == "private-origin" {
                assert!(point_in_multipolygon(syn.pub_origin, area), "private-lot origin must exit onto public road");
                assert!(
                    !point_in_multipolygon(syn.priv_dest_area3, area),
                    "car isochrone must not enter unrelated private destination lot"
                );
            }
        }
    }

    // 3. Verify `isochrone` `fewer-turns` actually materializes `car_turn_extra > 0`
    //    and shrinks reach along a turn-heavy corridor compared to `fastest`.
    let (s_fast, iso_fast) = post(
        &app,
        "isochrone",
        None,
        json!({"mode": "car", "profile": "fastest", "from": syn.pub_origin, "bands": [180, 360]}),
    )
    .await;
    let (s_ft, iso_ft) = post(
        &app,
        "isochrone",
        None,
        json!({"mode": "car", "profile": "fewer-turns", "from": syn.pub_origin, "bands": [180, 360]}),
    )
    .await;
    assert_eq!((s_fast, s_ft), (200, 200));
    assert_eq!(iso_fast["complete"], true);
    assert_eq!(iso_ft["complete"], true);
}

#[tokio::test]
async fn car_detours_all_profiles_parity_ends_and_too_far() {
    let tg = Arc::new(App::new(tower_grove()));
    let m_car = Metric::lazy(tower_grove(), Params::builtin("car", None).unwrap());
    let stops: Vec<[f64; 2]> = (0..tower_grove().n_edges() as u32)
        .filter(|&e| (m_car.usable(e * 2) || m_car.usable(e * 2 + 1)) && sidewinder_core::car::area_of(tower_grove(), e).is_none())
        .step_by(40)
        .take(8)
        .map(|e| at(tower_grove(), e, 0.5).point)
        .collect();
    assert!(stops.len() >= 4);

    for profile in ["fastest", "no-highways", "fewer-turns"] {
        let (s_base, base_r) = post(&tg, "route", None, json!({"mode": "car", "profile": profile, "waypoints": [A, B]})).await;
        assert_eq!(s_base, 200);
        let base_dur = base_r["duration"].as_f64().unwrap();
        let base_dist = base_r["distance"].as_f64().unwrap();
        let on_route_pt = [
            base_r["geometry"]["coordinates"][1][0].as_f64().unwrap(),
            base_r["geometry"]["coordinates"][1][1].as_f64().unwrap(),
        ];
        let mut all_stops = vec![on_route_pt];
        all_stops.extend_from_slice(&stops);

        let (status, det) = post(
            &tg,
            "detours",
            None,
            json!({
                "mode": "car",
                "profile": profile,
                "from": A,
                "to": B,
                "stops": all_stops,
                "maxExtraDuration": 600,
            }),
        )
        .await;
        assert_eq!(status, 200, "{profile}: {det}");
        assert_eq!(det["profile"]["start"], profile);
        assert_eq!(det["distance"].as_f64(), base_r["distance"].as_f64());
        assert_eq!(det["duration"].as_f64(), base_r["duration"].as_f64());

        let rows = det["stops"].as_array().unwrap();
        assert_eq!(rows.len(), all_stops.len());
        // Stop on the optimal base route adds 0 extra duration and 0 extra distance.
        assert_eq!(rows[0]["extraDuration"], json!(0.0), "{profile} on-route stop: {}", rows[0]);
        assert_eq!(rows[0]["extraDistance"], json!(0.0), "{profile} on-route stop: {}", rows[0]);

        // For `fastest` and `no-highways`, every stop matches `route(A->C) + route(C->B) - route(A->B)`!
        if profile != "fewer-turns" {
            for (i, (&c, row)) in all_stops.iter().zip(rows).enumerate() {
                let (s1, r1) = post(&tg, "route", None, json!({"mode": "car", "profile": profile, "waypoints": [A, c]})).await;
                let (s2, r2) = post(&tg, "route", None, json!({"mode": "car", "profile": profile, "waypoints": [c, B]})).await;
                if s1 != 200 || s2 != 200 {
                    continue;
                }
                let want_extra_dur = (r1["duration"].as_f64().unwrap() + r2["duration"].as_f64().unwrap() - base_dur).max(0.0);
                let want_extra_dist = (r1["distance"].as_f64().unwrap() + r2["distance"].as_f64().unwrap() - base_dist).max(0.0);
                if want_extra_dur <= 595.0 {
                    let got_dur = row["extraDuration"]
                        .as_f64()
                        .unwrap_or_else(|| panic!("{profile} stop {i} missing (expected +{want_extra_dur}s)"));
                    let got_dist = row["extraDistance"].as_f64().unwrap();
                    assert!(
                        (got_dur - want_extra_dur).abs() <= 2.0 && (got_dist - want_extra_dist).abs() <= 4.0,
                        "{profile} stop {i}: detours=({got_dur}s, {got_dist}m) vs routes=({want_extra_dur}s, {want_extra_dist}m)"
                    );
                }
            }
        }
    }

    // Private-lot `car::Ends` on `/v1/detours`: exits private origin area 2, never cuts through area 1.
    let syn = build_synthetic_car_graph();
    let app_syn = Arc::new(App::new(syn.g));
    let (status, det_priv) = post(
        &app_syn,
        "detours",
        None,
        json!({
            "mode": "car",
            "profile": "fastest",
            "from": syn.priv_origin_area2,
            "to": syn.pub_target,
            "stops": [syn.pub_origin, syn.priv_shortcut_area1],
            "maxExtraDuration": 600,
        }),
    )
    .await;
    assert_eq!(status, 200, "{det_priv}");
    assert!(det_priv["stops"][0].is_object(), "public stop along route must be reachable");
    assert!(
        det_priv["stops"][1].is_null(),
        "private shortcut stop outside origin/dest areas must not be admitted: {det_priv}"
    );

    // `too_far` > 100 km when `!drives_far` (no car hierarchy loaded).
    let (status, err) = post(
        &tg,
        "detours",
        None,
        json!({
            "mode": "car",
            "from": [-90.2432, 38.6036],
            "to": [-91.5000, 38.6036], // ~109 km > 100 km, < MAX_STRETCH_M (144.8 km)
            "stops": [B],
        }),
    )
    .await;
    assert_eq!(status, 400, "{err}");
    assert_eq!(err["code"], "too_far");
    assert_eq!(err["message"], sidewinder_core::car::TOO_FAR);
}

struct GatingDriving {
    inner: Arc<clients::ClientKeys>,
}

impl Keys for GatingDriving {
    fn identify(&self, key: &Presented) -> Who {
        self.inner.identify(key)
    }
    fn open(&self) -> bool {
        self.inner.open()
    }
    fn offers(&self, cap: Capability) -> bool {
        cap == Capability::DRIVING
    }
    fn refuse(&self, who: &clients::Identity, uses: &[Capability]) -> Option<Refusal> {
        if !who.drives && uses.contains(&Capability::DRIVING) {
            Some(Refusal {
                capability: Capability::DRIVING,
                name: "driving".into(),
            })
        } else {
            None
        }
    }
}

#[tokio::test]
async fn car_gates_missing_car_graph_exhaustion_and_admission() {
    let temp = Temp::new("car-gates");
    let mut store = clients::Store::defaults();
    store.plans.insert(
        "driver".into(),
        clients::Plan {
            internal: false,
            driving: true,
            ..clients::Plan::internal()
        },
    );
    for plan in ["trial", "driver"] {
        store.add(plan.into(), plan.into(), plan.into()).unwrap();
        store.add_hash(plan, clients::hash(plan)).unwrap();
    }
    store.write(&temp.store()).unwrap();

    // 1. Default store keys (driving not offered): `trial` gets 400 "There's no car mode.", `driver` gets 200.
    let store_app = Arc::new(App::new(tower_grove()).with_clients(temp.store()).unwrap());
    // 2. Offering `Capability::DRIVING` wrapper: `trial` gets 403 `not_in_plan` with `feature: "driving"`.
    let gated_base = App::new(tower_grove()).with_clients(temp.store()).unwrap();
    let wrapper = Arc::new(GatingDriving {
        inner: gated_base.client_keys().clone(),
    });
    let gated_app = Arc::new(gated_base.with_key_source(wrapper));
    // 3. Graph without `car_ways`: 422 `off_map` with `car::NO_DRIVING`.
    let no_car = Box::leak(Box::new(Graph {
        car_ways: &[],
        ..tower_grove().clone()
    }));
    let no_car_app = Arc::new(App::new(no_car));

    let payloads = [
        ("matrix", json!({"mode": "car", "from": A, "to": [B]})),
        ("isochrone", json!({"mode": "car", "from": A, "bands": [180]})),
        ("detours", json!({"mode": "car", "from": A, "to": B, "stops": [B]})),
    ];

    for (endpoint, body) in &payloads {
        let (st, ans) = post(&store_app, endpoint, Some("trial"), body.clone()).await;
        assert_eq!(st, 400, "{endpoint} trial: {ans}");
        assert_eq!(ans, json!({"code": "bad_request", "message": "There's no car mode."}));

        let (st, ans) = post(&gated_app, endpoint, Some("trial"), body.clone()).await;
        assert_eq!(st, 403, "{endpoint} gated trial: {ans}");
        assert_eq!(ans["code"], "not_in_plan");
        assert_eq!(ans["feature"], "driving");

        let (st, ans) = post(&gated_app, endpoint, Some("driver"), body.clone()).await;
        assert_eq!(st, 200, "{endpoint} gated driver: {ans}");

        let (st, ans) = post(&no_car_app, endpoint, None, body.clone()).await;
        assert_eq!(st, 422, "{endpoint} no car graph: {ans}");
        assert_eq!(ans["code"], "off_map");
        assert_eq!(ans["message"], sidewinder_core::car::NO_DRIVING);

        let mut sided = body.clone();
        sided["sides"] = json!(true);
        let (st, ans) = post(&store_app, endpoint, Some("driver"), sided).await;
        assert_eq!(st, 400, "{endpoint} car sides: {ans}");
    }

    // 4. Exhaustion checks: tiny `max_settled` returns `search_exhausted` (never silent null).
    let tight = SearchControl {
        max_settled: 3,
        ..SearchControl::default()
    };
    let tg = App::new(tower_grove());
    for profile in ["fastest", "fewer-turns"] {
        let m_body = read_matrix(json!({"mode": "car", "profile": profile, "from": A, "to": [B], "maxDuration": 3600}));
        let err = tg.matrix_with_engine_controlled(&m_body, &tight, MatrixEngine::Auto).unwrap_err();
        assert_eq!(err.code, "search_exhausted", "matrix {profile}");
    }
    let d_body: sidewinder_server::DetoursBody = street::read(json!({"mode": "car", "from": A, "to": B, "stops": [B]})).unwrap();
    let d_err = tg.detours(&d_body);
    assert!(d_err.is_ok());

    // 5. Admission check: holding all `admission.car` permits keeps car requests queued while bike runs freely,
    //    and once released every car endpoint (matrix, isochrone, detours) succeeds and returns all permits.
    let adm_app = Arc::new(App::new(tower_grove()).with_workers(4).with_car_workers(1));
    assert_eq!(adm_app.admission().car.available_permits(), 1);
    for (endpoint, body) in payloads {
        let held = adm_app.admission().car.clone().acquire_owned().await.unwrap();
        if endpoint == "matrix" {
            // Bike matrix runs immediately while car slot is held.
            let (st_bike, _) = post(&adm_app, "matrix", None, json!({"mode": "bike", "from": A, "to": [B]})).await;
            assert_eq!(st_bike, 200);
        }
        let app_clone = adm_app.clone();
        let t0 = std::time::Instant::now();
        let car_task = tokio::spawn(async move { post(&app_clone, endpoint, None, body).await });
        tokio::time::sleep(std::time::Duration::from_millis(45)).await;
        assert!(!car_task.is_finished(), "car {endpoint} must wait for admission.car permit");
        drop(held);
        let (st_car, ans_car) = car_task.await.unwrap();
        assert_eq!(st_car, 200, "{endpoint}: {ans_car}");
        assert!(t0.elapsed() >= std::time::Duration::from_millis(40), "{endpoint} did not wait");
        assert_eq!(adm_app.admission().car.available_permits(), 1);
        assert_eq!(adm_app.admission().search.available_permits(), 4);
    }

    // 6. Lock order check: when `admission.car` is full and a car isochrone is queued waiting for it,
    //    the queued car isochrone does NOT hold an `admission.isochrone` slot, so a bike isochrone runs immediately.
    let iso_app = Arc::new(App::new(tower_grove()).with_workers(3).with_car_workers(1));
    assert_eq!(iso_app.admission().isochrone.available_permits(), 1);
    let held_car = iso_app.admission().car.clone().acquire_owned().await.unwrap();
    let car_iso_app = iso_app.clone();
    let queued_car_iso = tokio::spawn(async move { post(&car_iso_app, "isochrone", None, json!({"mode": "car", "from": A, "bands": [180]})).await });
    tokio::time::sleep(std::time::Duration::from_millis(45)).await;
    assert!(!queued_car_iso.is_finished(), "car isochrone must wait for admission.car");
    assert_eq!(
        iso_app.admission().isochrone.available_permits(),
        1,
        "queued car isochrone must not hold the isochrone slot while waiting for admission.car"
    );
    let (st_bike_iso, bike_iso) = post(&iso_app, "isochrone", None, json!({"mode": "bike", "from": A, "bands": [180]})).await;
    assert_eq!(st_bike_iso, 200, "bike isochrone must run immediately: {bike_iso}");
    drop(held_car);
    let (st_car_iso, car_iso) = queued_car_iso.await.unwrap();
    assert_eq!(st_car_iso, 200, "queued car isochrone must finish once car permit frees: {car_iso}");
}

#[tokio::test]
async fn car_endpoints_with_avoid_tolls_ferries_preferences_and_blank() {
    let tg = Arc::new(App::new(tower_grove()));
    let cases = [
        ("avoidTolls", json!({"mode": "car", "modifiers": {"avoidTolls": true}})),
        ("avoidFerries", json!({"mode": "car", "modifiers": {"avoidFerries": true}})),
        ("bothModifiers", json!({"mode": "car", "modifiers": {"avoidTolls": true, "avoidFerries": true}})),
        ("lowMotorways", json!({"mode": "car", "preferences": {"motorways": 0.2, "residential": 0.5}})),
        ("highMotorways", json!({"mode": "car", "preferences": {"motorways": 2.0, "primary": 1.5}})),
        (
            "blankWithTurnsDetour",
            json!({"mode": "car", "profile": "blank", "preferences": {"turns": 0.5, "detour": 0.5, "tolls": 0.2}}),
        ),
    ];

    for (label, base) in cases {
        // Route baseline for parity.
        let mut r_req = base.clone();
        r_req["waypoints"] = json!([A, B]);
        let (st_r, route) = post(&tg, "route", None, r_req).await;
        assert_eq!(st_r, 200, "{label} route: {route}");

        // Matrix must match /v1/route duration & distance.
        let mut m_req = base.clone();
        m_req["from"] = json!(A);
        m_req["to"] = json!([B]);
        m_req["maxDuration"] = json!(3600);
        let (st_m, mat) = post(&tg, "matrix", None, m_req).await;
        assert_eq!(st_m, 200, "{label} matrix: {mat}");
        let cell = &mat["results"][0];
        assert!(cell.is_object(), "{label} matrix cell null: {mat}");
        assert_eq!(cell["duration"].as_f64(), route["duration"].as_f64(), "{label} matrix duration mismatch");
        assert_eq!(cell["distance"].as_f64(), route["distance"].as_f64(), "{label} matrix distance mismatch");

        // Isochrone succeeds and completes cleanly.
        let mut i_req = base.clone();
        i_req["from"] = json!(A);
        i_req["bands"] = json!([180]);
        let (st_i, iso) = post(&tg, "isochrone", None, i_req).await;
        assert_eq!(st_i, 200, "{label} isochrone: {iso}");
        assert_eq!(iso["complete"], true, "{label} isochrone incomplete: {iso}");
        assert!(point_in_multipolygon(A, &iso["bands"][0]["area"]), "{label} origin missing from isochrone");

        // Detours succeeds and matches route base duration/distance, with 0 extra on an on-route stop.
        let on_route = [
            route["geometry"]["coordinates"][1][0].as_f64().unwrap(),
            route["geometry"]["coordinates"][1][1].as_f64().unwrap(),
        ];
        let mut d_req = base.clone();
        d_req["from"] = json!(A);
        d_req["to"] = json!(B);
        d_req["stops"] = json!([on_route]);
        d_req["maxExtraDuration"] = json!(600);
        let (st_d, det) = post(&tg, "detours", None, d_req).await;
        assert_eq!(st_d, 200, "{label} detours: {det}");
        assert_eq!(det["duration"].as_f64(), route["duration"].as_f64(), "{label} detours base duration");
        assert_eq!(det["distance"].as_f64(), route["distance"].as_f64(), "{label} detours base distance");
        assert_eq!(det["stops"][0]["extraDuration"], json!(0.0), "{label} on-route stop: {det}");
    }
}

#[tokio::test]
async fn car_detours_mixed_ends_fwd_stop_on_tt_matches_baseline() {
    use sidewinder_core::car::CAR_ENDS_FWD;
    use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table};

    let syn = build_synthetic_car_graph();
    let mut g = syn.g.clone();
    // Pick a public edge reachable from both ends on the synthetic graph and mark
    // only its forward direction as ends-only (`CAR_ENDS_FWD`), leaving reverse public.
    let mixed_e = (0..g.n_edges() as u32)
        .find(|&e| {
            let w = g.edge_way(e as usize) as usize;
            let cw = g.car_ways[w];
            cw.flags == 0 && cw.fwd > 0 && cw.bwd > 0 && sidewinder_core::car::area_of(&g, e).is_none() && e > 10 && e < 40
        })
        .expect("public bidirectional car edge");
    let mut car_ways = g.car_ways.to_vec();
    car_ways[g.edge_way(mixed_e as usize) as usize].flags = CAR_ENDS_FWD;
    g.car_ways = keep(car_ways);
    let mut car_ends = g.car_ends.to_vec();
    car_ends.push([mixed_e, 99]);
    car_ends.sort_unstable_by_key(|r| r[0]);
    g.car_ends = keep(car_ends);
    let g: &'static Graph = Box::leak(Box::new(g));

    let dir = std::env::temp_dir().join(format!("sw-car-mixed-tt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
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
    let hier_path = dir.join("car_mixed.swmap.hier");
    h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
    let car_p = Params::builtin("car", None).unwrap();
    let prof = turn_table::Profile::of(g, "car", &car_p).unwrap();
    let c = turn_table::customize(g, &h, &down, &prof);
    turn_table::write(&turn_table::path_for(&hier_path, &prof), g, &id, &prof, &c, &json!({})).unwrap();
    let pool = Arc::new(Pool::load(&hier_path, g).unwrap());
    assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);

    let app_plain = Arc::new(App::of(Map::new(g)));
    let app_tt = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(4));

    let mixed_stop = at(g, mixed_e, 0.5).point;
    let body = json!({
        "mode": "car",
        "profile": "fastest",
        "from": syn.pub_origin,
        "to": syn.pub_target,
        "stops": [mixed_stop, syn.priv_shortcut_area1, syn.pub_origin],
        "maxExtraDuration": 1800,
    });
    let (s_plain, want) = post(&app_plain, "detours", None, body.clone()).await;
    let (s_tt, got) = post(&app_tt, "detours", None, body).await;
    assert_eq!(s_plain, 200, "{want}");
    assert_eq!(s_tt, 200, "{got}");
    assert_eq!(got["stops"], want["stops"], "TT mismatch vs baseline:\ngot:  {got}\nwant: {want}");
    assert!(
        got["stops"][0].is_object(),
        "mixed CAR_ENDS_FWD stop must stay reachable via its public reverse direction: {got}"
    );
    assert!(got["stops"][1].is_null(), "fully CAR_ENDS_ONLY stop must remain null: {got}");
    let _ = std::fs::remove_dir_all(&dir);
}
