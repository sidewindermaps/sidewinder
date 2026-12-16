//! Shared helpers for integration tests in `crates/server/tests/`.

pub use sidewinder_core::test_support::Network;

use axum::body::Bytes;
use http_body::Body as HttpBody;
use sidewinder_core::graph::Graph;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

/// Cached Tower Grove fixture graph (OpenStreetMap data, ODbL).
pub fn tower_grove() -> &'static Graph {
    static G: OnceLock<&'static Graph> = OnceLock::new();
    G.get_or_init(|| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let extract = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).expect("read fixture");
        Box::leak(Box::new(sidewinder_build::build(extract, None).expect("build fixture").0))
    })
}

/// Unique temporary directory cleaned up on drop.
pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new(prefix: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("sidewinder-{prefix}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn store(&self) -> PathBuf {
        self.0.join("clients.json")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A body which panics if any frame is polled — proves auth/admission did not
/// read a byte of the request body.
pub struct UnreadBody;

impl HttpBody for UnreadBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        panic!("request body read before authentication or for a non-body endpoint")
    }
}
