//! The API's paths, in one place: the engine's, and the places and geocode
//! families' that the cloud mounts (mounted places and
//! geocode families). Each endpoint declares its path when it's
//! mounted (`Endpoint`), and `public` lists what a server mounts;
//! downstream path tests check that Caddy's `@api` line
//! (reverse proxy config) and docs/API.md hold the same list, with transit and
//! blended search on. A path left off Caddy's line never reaches Sidewinder
//! from outside.

macro_rules! public_paths {
    ($($name:ident = $path:literal,)*) => {
        $(pub const $name: &str = $path;)*
    };
}

public_paths! {
    HEALTH = "/v1/health",
    JOURNEY = "/v1/journey",
    ROUTE = "/v1/route",
    SNAP = "/v1/snap",
    LOOP = "/v1/loop",
    SKETCH = "/v1/sketch",
    DETOURS = "/v1/detours",
    MATRIX = "/v1/matrix",
    ANNOTATE = "/v1/annotate",
    ISOCHRONE = "/v1/isochrone",
    TRANSIT = "/v1/transit",
    TRANSIT_BOARD = "/v1/transit/board",
    TRANSIT_LAST_DEPARTURE = "/v1/transit/last-departure",
    TRANSIT_SOURCES = "/v1/transit/sources",
    PLACES_CATEGORIES = "/v1/places/categories",
    PLACES_SEARCH = "/v1/places/search",
    // Routed only with `serve --blended-search` (a mounted geocode family answers it).
    PLACES_AUTOCOMPLETE = "/v1/places/autocomplete",
    PLACES_GET = "/v1/places/get",
    PLACES_ALONG = "/v1/places/along",
    PLACES_TILES = "/v1/places/tiles/{z}/{x}/{y}",
    GEOCODE_REVERSE = "/v1/geocode/reverse",
    GEOCODE_GET = "/v1/geocode/get",
    // A custom profile's own long-trip weights, made ahead (#87, milestone 6).
    PREPARE = "/v1/profiles/prepare",
}

/// Every path this server answers, whatever its method or key: health, and
/// each keyed endpoint it mounts (`endpoints`). The transit paths are
/// mounted only with `--transit`, autocomplete only with blended search;
/// tiles' last three segments are axum's `{z}/{x}/{y}`, which Caddy's line
/// ends in `*`.
pub fn public(app: &crate::App) -> Vec<&'static str> {
    std::iter::once(HEALTH).chain(crate::endpoints(app).into_iter().map(|e| e.path)).collect()
}
