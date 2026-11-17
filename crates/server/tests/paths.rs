//! The engine's public paths are the endpoints its server mounts, as each
//! declares itself (`sidewinder_server::paths::public`), here with transit
//! on. These tests check that the router answers each one and that the
//! engine's API doc (engine/docs/API.md, the export's docs/API.md) names
//! each one. The cloud's server mounts places' and
//! geocode's beside them: downstream path tests check the
//! whole list against Caddy's `@api` line and API.md.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sidewinder_core::graph::Graph;
use sidewinder_server::{App, paths, router};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

fn graph() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read the fixture");
        Box::leak(Box::new(sidewinder_build::build(ex, None).expect("build the fixture").0))
    })
}

/// Every engine path mounted: keys set, transit on.
fn app() -> Arc<App> {
    Arc::new(App::new(graph()).with_keys(vec!["a-key".into()]).with_transit())
}

#[test]
fn the_list_has_no_duplicates() {
    let public = paths::public(&app());
    let set: BTreeSet<_> = public.iter().collect();
    assert_eq!(set.len(), public.len());
    assert!(public.iter().all(|p| p.starts_with("/v1/") || p.starts_with("/v2/")));
}

#[tokio::test]
async fn every_listed_path_is_routed() {
    // With keys set and none sent, a routed path answers 401 (or 405 for a
    // method it doesn't take); only a path with no route answers 404.
    let app = app();
    for path in paths::public(&app) {
        let res = router(app.clone()).oneshot(Request::post(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_ne!(res.status(), StatusCode::NOT_FOUND, "{path} has no route");
    }
    let res = router(app).oneshot(Request::post("/v1/not-a-path").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[test]
fn the_api_doc_names_each_engine_path() {
    let doc = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/API.md")).unwrap();
    for path in paths::public(&app()) {
        assert!(
            doc.contains(&format!("`{path}`")) || doc.contains(path),
            "the engine's docs/API.md doesn't name {path}"
        );
    }
}
