//! The engine's HTTP API paths, in one place. Each endpoint declares its
//! path when it's mounted (`Endpoint`), and `public` lists every path mounted
//! on a server (including any extension families).

macro_rules! public_paths {
    ($($name:ident = $path:literal,)*) => {
        $(pub const $name: &str = $path;)*
    };
}

public_paths! {
    HEALTH = "/v1/health",
    COVERAGE = "/v1/coverage",
    JOURNEY = "/v1/journey",
    ROUTE = "/v1/route",
    COMPARE = "/v1/compare",
    TRADEOFFS = "/v1/tradeoffs",
    SNAP = "/v1/snap",
    LOOP = "/v1/loop",
    SKETCH = "/v1/sketch",
    DETOURS = "/v1/detours",
    MATRIX = "/v1/matrix",
    ANNOTATE = "/v1/annotate",
    ISOCHRONE = "/v1/isochrone",
    CORRIDORS = "/v1/corridors",
    TRANSIT = "/v1/transit",
    TRANSIT_BOARD = "/v1/transit/board",
    TRANSIT_LAST_DEPARTURE = "/v1/transit/last-departure",
    TRANSIT_SOURCES = "/v1/transit/sources",
    // A custom profile's own long-trip weights, made ahead.
    PREPARE = "/v1/profiles/prepare",
}

/// Every path this server answers, whatever its method or key: health, and
/// each keyed endpoint it mounts (`endpoints`). The transit paths are
/// mounted only with `--transit`.
pub fn public(app: &crate::App) -> Vec<&'static str> {
    std::iter::once(HEALTH).chain(crate::endpoints(app).into_iter().map(|e| e.path)).collect()
}
