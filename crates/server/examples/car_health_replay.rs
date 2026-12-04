//! #91: serialize both public health responses through the real router, offline.
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use sidewinder_core::{graph, hierarchy};
use sidewinder_server::{App, Map, router};
use std::sync::Arc;
use tower::ServiceExt;
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let g = Box::leak(Box::new(graph::load(&path)?));
    let mut map = Map::new(g).with_region(path.file_stem().unwrap().to_str().unwrap());
    let hier = hierarchy::path_for(&path);
    if hier.exists() {
        map = map.with_hierarchy(Some(Arc::new(hierarchy::Pool::load(&hier, g)?)));
    }
    let app = Arc::new(App::of(map));
    app.warm();
    let service = router(app);
    for uri in ["/v1/health", "/v1/health?coverage=0"] {
        let response = service.clone().oneshot(Request::get(uri).body(Body::empty())?).await?;
        anyhow::ensure!(response.status().is_success(), "{}", response.status());
        let bytes = to_bytes(response.into_body(), 64 << 20).await?;
        println!("{}", std::str::from_utf8(&bytes)?);
    }
    Ok(())
}
