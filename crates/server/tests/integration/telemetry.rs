//! Integration tests for runtime telemetry (`pageFaults` and Turn-Table CCH
//! `Outcome` counters) and internal-only `/v1/health` visibility.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::hierarchy::{Junctions, OrderParams, Pool, junction_hierarchy, junction_order, turn_table, weights};
use sidewinder_core::kinds::N_VIA_BAN;
use sidewinder_core::test_support::{Network, at};
use sidewinder_core::via_bans;
use sidewinder_server::{App, Map, MatrixBody, MatrixEngine, router, street};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sw-srv-telemetry-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn keep<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

fn via_ban_graph_and_pool(dir: &Path) -> (&'static Graph, Arc<Pool>) {
    let mut net = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_970_000, 380_000_000],
        [-899_960_000, 380_000_000],
        [-899_980_000, 380_010_000],
    ]);
    net.edge(0, 1); // e0 (de 0, 1)
    net.edge(1, 2); // e1 (de 2, 3)
    net.edge(2, 3); // e2 (de 4, 5)
    net.edge(1, 4); // e3 (de 6, 7)
    net.edge(4, 2); // e4 (de 8, 9)
    // Extend past `MIN_NETWORK_EDGES` (200) so `Snapper` keeps the component.
    let mut prev = 3u32;
    for k in 0..200u32 {
        let mut pt = net.nodes[3];
        pt[0] += ((k + 1) * 1000) as i32;
        let next = net.nodes.len() as u32;
        net.nodes.push(pt);
        net.flags.push(0);
        net.edge(prev, next);
        prev = next;
    }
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
    let g: &'static Graph = Box::leak(Box::new(g));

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
    let hier_path = dir.join("viaban.swmap.hier");
    let meta = json!({"graph": sidewinder_core::hierarchy::stamp_of(g)});
    h.write(&hier_path, &meta).unwrap();

    let p = Params::builtin("direct", None).unwrap();
    let w_prof = weights::Profile::of(g, "direct", &p);
    let w_cust = weights::customize(g, &h, &down, &w_prof);
    weights::write(&weights::path_for(&hier_path, &w_prof), g, &id, &w_prof, &w_cust, &json!({})).unwrap();

    let tt_prof = turn_table::Profile::of(g, "direct", &p).unwrap();
    let tt_cust = turn_table::customize(g, &h, &down, &tt_prof);
    turn_table::write(&turn_table::path_for(&hier_path, &tt_prof), g, &id, &tt_prof, &tt_cust, &json!({})).unwrap();

    let pool = Pool::load(&hier_path, g).unwrap();
    assert!(pool.refused.is_empty(), "refused: {:?}", pool.refused);
    (g, Arc::new(pool))
}

fn write_key_store(dir: &Path) -> PathBuf {
    let path = dir.join("clients.json");
    let mut store = sidewinder_server::clients::Store::defaults();
    store.add("internal".into(), "Internal".into(), "internal".into()).unwrap();
    store.add_hash("internal", sidewinder_server::clients::hash("int-key")).unwrap();
    store.add("public".into(), "Public".into(), "standard".into()).unwrap();
    store.add_hash("public", sidewinder_server::clients::hash("pub-key")).unwrap();
    store.write(&path).unwrap();
    path
}

async fn get_health(r: &axum::Router, uri: &str, key: Option<&str>) -> Value {
    let mut req = Request::get(uri);
    if let Some(key) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let res = r.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{uri} key={key:?}");
    let bytes = to_bytes(res.into_body(), 16 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn health_exposes_telemetry_only_to_internal_callers_and_records_via_ban_fallback() {
    let dir = scratch_dir("route-visibility");
    let (g, pool) = via_ban_graph_and_pool(&dir);
    let store_path = write_key_store(&dir);
    let app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))).with_clients(store_path).unwrap());
    let r = router(app.clone());

    // Before any traffic, internal health exposes telemetry; public callers do not.
    for uri in ["/v1/health", "/v1/health?coverage=0"] {
        let internal = get_health(&r, uri, Some("int-key")).await;
        assert!(internal.get("telemetry").is_some(), "{uri}: {internal}");
        assert_eq!(internal["telemetry"]["threadRusageSupported"], cfg!(target_os = "linux"));
    }
    for (uri, key) in [
        ("/v1/health", None),
        ("/v1/health?coverage=1", None),
        ("/v1/health", Some("pub-key")),
        ("/v1/health?coverage=1", Some("pub-key")),
    ] {
        let public = get_health(&r, uri, key).await;
        assert!(public.get("telemetry").is_none(), "{uri} key={key:?}: {public}");
    }

    let a = at(g, 0, 0.2).point;
    let b = at(g, 2, 0.8).point;

    // Forward route hits the via-ban [0, 2, 4] and must record ViaBanFallback.
    let fwd_req = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer int-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&json!({"waypoints": [a, b], "profile": "direct"})).unwrap()))
        .unwrap();
    let res = r.clone().oneshot(fwd_req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Reverse route avoids the via-ban and must record Used.
    let rev_req = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer int-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&json!({"waypoints": [b, a], "profile": "direct"})).unwrap()))
        .unwrap();
    let res = r.clone().oneshot(rev_req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let internal = get_health(&r, "/v1/health?coverage=0", Some("int-key")).await;
    let bike = &internal["telemetry"]["turnTable"]["bike"];
    assert_eq!(bike["viaBanFallback"], 1, "{internal}");
    assert_eq!(bike["used"], 1, "{internal}");
    assert_eq!(bike["ineligible"], 0, "{internal}");
    assert_eq!(bike["noPublicRoute"], 0, "{internal}");
    assert_eq!(bike["unpackFallback"], 0, "{internal}");

    let pf = &internal["telemetry"]["pageFaults"];
    if cfg!(target_os = "linux") {
        assert_eq!(pf["requests"], 2, "{internal}");
        assert_eq!(
            pf["warmRequests"].as_u64().unwrap() + pf["coldRequests"].as_u64().unwrap(),
            2,
            "{internal}"
        );
    } else {
        assert_eq!(pf["requests"], 0, "{internal}");
    }

    // Even after traffic, public callers must never see telemetry.
    assert!(get_health(&r, "/v1/health", None).await.get("telemetry").is_none());
    assert!(get_health(&r, "/v1/health", Some("pub-key")).await.get("telemetry").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn matrix_turn_table_records_via_ban_fallback_and_used() {
    let dir = scratch_dir("matrix-tt");
    let (g, pool) = via_ban_graph_and_pool(&dir);
    let app = App::of(Map::new(g).with_hierarchy(Some(pool)));

    let a = at(g, 0, 0.2).point;
    let b = at(g, 2, 0.8).point;
    let body: MatrixBody = street::read(json!({"from": a, "to": [b, a], "profile": "direct"})).unwrap();
    app.matrix_with_engine(&body, MatrixEngine::TurnTableShared).unwrap();

    let h = app.health();
    let matrix_bike = &h["telemetry"]["matrixTurnTable"]["bike"];
    assert_eq!(matrix_bike["viaBanFallback"], 1, "{h}");
    assert_eq!(matrix_bike["used"], 1, "{h}");
    // Single-leg route counters must stay isolated from matrix cell counts.
    let route_bike = &h["telemetry"]["turnTable"]["bike"];
    assert_eq!(route_bike["viaBanFallback"], 0, "{h}");
    assert_eq!(route_bike["used"], 0, "{h}");

    let _ = std::fs::remove_dir_all(&dir);
}
