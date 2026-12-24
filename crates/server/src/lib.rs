//! Sidewinder's HTTP API, version 1 (docs/API.md).
//!
//! Every endpoint that plans on streets takes the street choice (mode,
//! profile, preferences, modifiers: `street.rs`), every request is read
//! strictly, and every answer carries `meta`, `attribution` and the `profile`
//! it was routed on.
//!
//! - `POST /v1/route`: a route's GeoJSON line, its steps, the street classes
//!   and the bike infrastructure it rides (`infra`), and the busy streets it
//!   crosses, with or without a light (`crossings`).
//! - `POST /v1/detours`: how much each of a list of stops adds to a trip.
//! - `POST /v1/matrix`: travel times from one point to many.
//! - `POST /v1/isochrone`: the area within a few times of a point, as polygons.
//! - `POST /v1/loop`: a closed ride or walk near a distance or time target.
//! - `POST /v1/sketch`: a hand-drawn line fitted to streets and paths.
//! - `POST /v1/snap`: a map tap placed on a nearby usable street or path.
//! - `POST /v1/annotate`: the bike infrastructure and busy crossings along
//!   any line drawn on streets (a saved route, a GPX track).
//! - `GET /v1/health`: what the server has loaded, and how fresh its map is.
//!
//! Errors are `{"code": ..., "message": ...}`: a code for the caller and
//! words for a rider, one meaning a code (docs/API.md, "Errors"). When the
//! server has keys, every POST and metered GET needs one (`Authorization: Bearer <key>`);
//! `/v1/health`, `/v1/coverage`, and `/v1/transit/sources` may be called without one
//! for public metadata.
//!
//! ```text
//! curl -s localhost:8780/v1/route -H 'Content-Type: application/json' \
//!   -d '{"waypoints": [[-90.3245, 38.6128], [-90.2555, 38.6075]], "mode": "bike", "profile": "safer"}'
//! ```

use anyhow::Result;
use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::crossings::Index as CrossingIndex;
use sidewinder_core::graph::Graph;
use sidewinder_core::search::SearchStopped;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// Shared by every endpoint: the maps, the request pipeline, the answer's shape.
pub mod admission;
pub mod family;
pub mod gates;
mod http_timeout;
mod map;
mod metric_key;
mod polyline;
mod shape;
mod telemetry;
pub use admission::{AllowedMethod, Endpoint, QueueKind};
pub use family::{Family, Mount};
pub use map::{DEFAULT_REGION, Map};
pub use shape::{GeometryFormat, Leg, piece_traffic_label, shape, shape_legs, shape_legs_kept, shape_legs_kept_with_levels, shape_with_cues};

// The endpoints, a family a module: each its request, checks, handler and answer.
mod annotate;
pub mod compare;
mod corridors;
pub mod coverage;
mod detours;
mod explore;
pub mod health;
pub mod isochrone;
mod journey;
mod loops;
mod matrix;
pub mod profiles;
mod route;

mod sketch;
mod snap;
pub mod tradeoffs;
pub mod transit;
pub mod trip_end;
pub use annotate::{AnnotateBody, audit_crossings_for_group, remap_group, unmatched_spans};
pub use compare::{CompareBody, CompareSpec};
pub use corridors::CorridorsBody;
pub use detours::DetoursBody;
pub use isochrone::IsochroneBody;
pub use loops::LoopBody;
#[doc(hidden)]
pub use matrix::MatrixEngine;
pub use matrix::{MatrixBody, top_speed};
pub use route::{Alternatives, RouteBody};
pub use sketch::SketchBody;
pub use snap::SnapBody;
pub use tradeoffs::{BudgetRequest, TradeoffsBody};
pub use transit::{Transit, TransitBody};

// What the endpoints share: the street choice, avoid areas, pass-by points,
// places passed, turn steps' cues, the route answer's extras.
mod avoid;
pub mod cues;
mod parks;
mod pass_by;
mod pass_places;
pub mod paths;
pub mod place_list;
pub mod place_source;
mod ramps;
pub mod refs;
pub mod street;
mod walk_tuning;
pub use avoid::Avoid;
pub use cues::{Cue, Cues};
pub use pass_by::{Waypoint, WaypointObject};
pub use pass_places::PassPlaces;

// Keys, plans, usage, share docks and customization: what the server holds
// beside its maps.
pub mod clients;
pub mod customizer;
pub mod origins;
pub mod share;
pub mod usage;

/// Plenty for 30 waypoints, without buffering an unbounded request.
const MAX_BODY_BYTES: usize = 1 << 20;
/// How long a request waits, from its arrival, for a free search before
/// answering "busy", so a client's timeout comes well after. One deadline
/// covers every wait a request has (an isochrone's slot, then a search).
const QUEUE_WAIT: Duration = Duration::from_secs(5);

const NOT_NEAR: &str = "One of those points isn't near a street or path. Try moving it.";
const DISCONNECTED_MAPS: &str = "The route can't go on from that stop: two regions' streets are more than 50 m apart there. Try moving the stop.";
const NO_WAY: &str = "There's no way through between those points.";
/// A rider's words for a trip too long to plan.
fn too_far(mode: &str) -> &'static str {
    match mode {
        "walk" => "That's too far to plan on foot.",
        "car" => sidewinder_core::car::TOO_FAR,
        _ => "That's too far to plan by bike.",
    }
}

/// The mode a model is for, as `too_far` names it.
fn mode_of(p: &Params) -> &'static str {
    if p.is_car() {
        "car"
    } else if p.foot {
        "walk"
    } else {
        "bike"
    }
}
/// A client's words for a point that isn't a [lng, lat].
const NOT_A_POINT: &str = "A point is off the map.";
const NO_MAP: &str = "There's no map there yet.";

/// A problem a rider can act on: the HTTP status to answer with (a client's
/// RoutingError), a code for the caller, words for the rider, and an optional
/// machine-readable `reason` beside `code` (for example `"queue"` or `"lookup"`
/// on a 503 `busy` response).
#[derive(Debug, PartialEq)]
pub struct Problem {
    pub status: u16,
    /// One meaning a code (docs/API.md, "Errors"): bad_request, too_far,
    /// off_map, not_near, no_route, search_exhausted, unauthorized, internal, ...
    pub code: &'static str,
    pub message: String,
    /// Optional machine-readable detail beside `code`: on 503 `busy`,
    /// `"queue"` when a queue or worker pool is full, `"lookup"` when
    /// looking up a stop's `ref` timed out or its source was busy, or
    /// `"timeout"` when an endpoint's work deadline elapsed.
    pub reason: Option<&'static str>,
}

impl Problem {
    /// `busy` reason: the admission queue or worker pool is full, or no
    /// worker came free within the wait deadline.
    pub const REASON_QUEUE: &'static str = "queue";
    /// `busy` reason: looking up a stop's `ref` timed out or its source was busy.
    pub const REASON_LOOKUP: &'static str = "lookup";
    /// `busy` reason: a running request exceeded its own work deadline.
    pub const REASON_TIMEOUT: &'static str = "timeout";

    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Problem {
        Problem {
            status,
            code,
            message: message.into(),
            reason: None,
        }
    }

    pub fn bad(message: impl Into<String>) -> Problem {
        Problem::new(400, "bad_request", message)
    }

    /// Sets `reason` beside `code` in the error JSON.
    pub fn with_reason(mut self, reason: &'static str) -> Problem {
        self.reason = Some(reason);
        self
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.reason {
            Some(reason) => write!(f, "{} {} ({reason}): {}", self.status, self.code, self.message),
            None => write!(f, "{} {}: {}", self.status, self.code, self.message),
        }
    }
}

impl std::error::Error for Problem {}

pub use sidewinder_core::coverage::Coverage;

/// Each body's street choice, set once it's read (`street::read`).
macro_rules! street_request {
    ($($body:ty => $endpoint:ident),* $(,)?) => {
        $(
            impl $crate::street::Request for $body {
                const ENDPOINT: $crate::street::Endpoint = $crate::street::Endpoint::$endpoint;
                fn resolved(&mut self, street: sidewinder_core::preferences::Resolved) {
                    self.street = Some(street);
                }
            }
            impl $body {
                /// The street choice, resolved.
                pub fn street(&self) -> &sidewinder_core::preferences::Resolved {
                    $crate::street::of(&self.street)
                }
            }
        )*
    };
}
pub(crate) use street_request;

/// [lng, lat] from a point as sent, if it's on the map.
fn point(p: &[f64]) -> Result<[f64; 2], Problem> {
    match *p {
        [lng, lat, ..] if (-180.0..=180.0).contains(&lng) && (-90.0..=90.0).contains(&lat) => Ok([lng, lat]),
        _ => Err(Problem::bad(NOT_A_POINT)),
    }
}

/// The server: its maps (one a region), and what it holds beside them: keys
/// and plans, usage, the queues, health, transit, places, share docks and the
/// customizer. Built with `App::of` and the `with_` builders, served by
/// `router` or `serve`; each endpoint adds its own `impl App` in its module.
pub struct App {
    /// The maps, North America's first (`sidewinder serve --graph`, in order).
    maps: Vec<Map>,
    /// Who may ask (`admission::Keys`): `client_keys`, or a custom wrapper
    /// installed with `with_key_source`.
    keys: Arc<dyn admission::Keys>,
    /// The engine's keys: the environment's and the client store. With
    /// none, anyone may ask.
    client_keys: Arc<clients::ClientKeys>,
    usage: Arc<usage::Meter>,
    /// Who waits where: every registered queue and the search pools
    /// (searches, car, isochrones).
    admission: admission::Admission,
    /// Fixed walking parameters for a local bench server; never supplied over HTTP.
    walk_params: Option<HashMap<String, Params>>,
    /// Both health answers, prepared before the router accepts requests.
    health: OnceLock<Arc<health::Health>>,
    /// Per-audience coverage fragments, prepared before the router accepts requests.
    coverage: OnceLock<Arc<coverage::CoverageCache>>,
    /// Transit's endpoints (`--transit`): off unless asked for.
    transit: bool,
    /// Embedded interactive local viewer (`/`, `/explore`, `/demo`): off unless asked for.
    explore: bool,
    /// Normalized extra non-loopback hostnames/IPs allowed in `Host`/`Origin`
    /// headers on open (keyless) servers (`--host` bind address and `--allow-host`).
    allowed_hosts: Vec<String>,
    /// Mounted endpoint families, in mount order, with their routes.
    families: Vec<family::Mounted>,
    /// Where a route's places come from (`passPlaces`, a pass-by point's
    /// `place`): a places source, or none.
    place_source: Option<Arc<dyn place_source::PlaceSource>>,
    /// Where a stop's `ref` is looked up (a geocoder, a places file), or
    /// none: a ref is then refused.
    ref_source: Option<Arc<dyn refs::RefSource>>,
    share: Option<share::Share>,
    /// On-demand customization: None unless a region's customizer is on.
    customizer: Option<Arc<customizer::Runner>>,
    /// Lock-free runtime telemetry (page faults and turn-table outcomes).
    pub(crate) telemetry: Arc<telemetry::Telemetry>,
}

impl App {
    pub fn new(g: &'static Graph) -> App {
        Self::of(Map::new(g))
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn indexed_for_test(g: &'static Graph, crossings: CrossingIndex) -> App {
        Self::of(Map::indexed(g, crossings))
    }

    /// A server for one map; add more with `with_map`.
    pub fn of(mut map: Map) -> App {
        sidewinder_core::credit::prepare();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let client_keys = Arc::new(clients::ClientKeys::default());
        let telemetry = Arc::new(telemetry::Telemetry::default());
        map.telemetry = telemetry.clone();
        App {
            maps: vec![map],
            keys: client_keys.clone(),
            client_keys,
            usage: usage::Meter::open(None).expect("in-memory usage"),
            admission: admission::Admission::new(workers),
            walk_params: None,
            health: OnceLock::new(),
            coverage: OnceLock::new(),
            transit: false,
            explore: false,
            allowed_hosts: Vec::new(),
            families: Vec::new(),
            place_source: None,
            ref_source: None,
            share: None,
            customizer: None,
            telemetry,
        }
    }

    /// Where a route's places come from (`passPlaces`, a pass-by point's `place`).
    pub fn with_place_source(mut self, source: Arc<dyn place_source::PlaceSource>) -> App {
        self.place_source = Some(source);
        self
    }

    /// Writes the day's usage now, for tests that read it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn usage_flush_for_test(&self) {
        self.usage.flush().expect("usage flushed");
    }

    /// Every place in a queue, by name, until the guard is dropped: for
    /// tests that show a full queue turns requests away before their bodies.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn hold_queue_for_test(&self, name: &str) -> tokio::sync::OwnedSemaphorePermit {
        let queue = self.admission.queue(name);
        queue.clone().acquire_many_owned(queue.available_permits() as u32).await.expect("the permits")
    }

    /// Every routing permit, until the guard is dropped: for tests that
    /// show what does and doesn't wait on routing.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn hold_search_permits_for_test(&self) -> tokio::sync::OwnedSemaphorePermit {
        let n = self.admission.search.available_permits() as u32;
        self.admission.search.clone().acquire_many_owned(n).await.expect("the permits")
    }

    /// Another region's map. A leg goes to the first map that suits it, so
    /// North America's comes first.
    pub fn with_map(mut self, mut map: Map) -> App {
        // The maps' kept weights share one budget (`with_weight_cache_mb`).
        if map.lazy_weights
            && let Some(pool) = self.maps.iter().find(|m| m.lazy_weights).map(|m| m.weight_pool.clone())
        {
            map = map.with_weight_pool(pool);
        }
        map.telemetry = self.telemetry.clone();
        self.maps.push(map);
        self.health.take();
        self.coverage.take();
        self
    }

    /// Serve transit (`--transit`): the endpoints, and maps' timetables in health.
    pub fn with_transit(mut self) -> App {
        self.transit = true;
        self.health.take();
        self.coverage.take();
        self
    }

    /// Mount the embedded interactive local viewer at `/`, `/explore`, and `/demo`.
    pub fn with_explore(mut self) -> App {
        self.explore = true;
        self
    }

    /// Record the configured `--host` bind address so open-server `Host` and
    /// `Origin` checks permit an explicitly bound non-loopback interface
    /// alongside loopback hosts (`localhost`, `127.0.0.1`, `[::1]`).
    pub fn with_bind_host(mut self, host: &str) -> App {
        if let Some(norm) = origins::normalize_bind_host(host)
            && !self.allowed_hosts.contains(&norm)
        {
            self.allowed_hosts.push(norm);
        }
        self
    }

    /// Add extra hostnames or IP addresses (for Docker service names, LAN IPs,
    /// or reverse-proxy hostnames) permitted in `Host` and `Origin` headers on
    /// an open (keyless) server alongside loopback hosts.
    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> App
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for host in hosts {
            if let Some(norm) = origins::normalize_bind_host(host.as_ref())
                && !self.allowed_hosts.contains(&norm)
            {
                self.allowed_hosts.push(norm);
            }
        }
        self
    }

    /// Whether the embedded interactive local viewer is enabled.
    pub fn explore_enabled(&self) -> bool {
        self.explore
    }

    /// The maps, in order.
    pub fn maps(&self) -> &[Map] {
        &self.maps
    }

    /// At most this many searches at once; more wait, then answer "busy".
    pub fn with_workers(mut self, n: usize) -> App {
        self.engine_keys_only("with_workers");
        self.admission.set_workers(n);
        self
    }

    /// At most this many drives at once, within the general search limit.
    /// Apply after `with_workers` to override its one-in-six default.
    pub fn with_car_workers(mut self, n: usize) -> App {
        self.admission.set_car_workers(n);
        self
    }

    /// Keep no graph-sized bike weight caches on any map, including during
    /// warm-up: every map keeps weights as they're worked out, in one pool
    /// of `weight_cache::DEFAULT_MB` for them all.
    pub fn with_lazy_weights(mut self) -> App {
        self.maps = self.maps.into_iter().map(Map::with_lazy_weights).collect();
        self.with_weight_cache_mb(sidewinder_core::weight_cache::DEFAULT_MB)
    }

    /// One pool of up to `mb` MiB for every lazy map's kept weights,
    /// 0 for none: the budget holds across all the maps.
    pub fn with_weight_cache_mb(mut self, mb: usize) -> App {
        let pool = sidewinder_core::weight_cache::WeightPool::with_mb(mb);
        self.maps = self
            .maps
            .into_iter()
            .map(|m| if m.lazy_weights { m.with_weight_pool(pool.clone()) } else { m })
            .collect();
        self
    }

    /// The fixed walking parameters (`with_walk_params`), if any.
    pub fn walk_params(&self) -> Option<&HashMap<String, Params>> {
        self.walk_params.as_ref()
    }

    /// Read a fixed set of walking changes. `serve` then requires a loopback IP.
    pub fn with_walk_params(mut self, value: &Value) -> Result<App> {
        self.walk_params = Some(walk_tuning::parse(value)?);
        Ok(self)
    }

    /// Requests must then carry one of these keys.
    pub fn with_keys(mut self, keys: Vec<String>) -> App {
        self.engine_keys_only("with_keys");
        self.client_keys = Arc::new(self.client_keys.with_env(&keys));
        self.keys = self.client_keys.clone();
        self
    }

    pub fn with_clients(mut self, path: std::path::PathBuf) -> Result<App> {
        self.engine_keys_only("with_clients");
        self.client_keys = Arc::new(self.client_keys.with_store(path)?);
        self.keys = self.client_keys.clone();
        Ok(self)
    }

    /// Who may ask, in place of the engine's own keys (e.g., an external key
    /// and plan source wrapping `ClientKeys`). Set once the engine's keys,
    /// workers and usage directory are configured, since wrappers build on them.
    pub fn with_key_source(mut self, keys: Arc<dyn admission::Keys>) -> App {
        self.keys = keys;
        self
    }

    /// Who may ask: the engine's keys, or what `with_key_source` set.
    pub fn keys(&self) -> &Arc<dyn admission::Keys> {
        &self.keys
    }

    /// The engine's keys: the environment's and the client store.
    pub fn client_keys(&self) -> &Arc<clients::ClientKeys> {
        &self.client_keys
    }

    /// Keys around the engine's are built on its keys, workers and meter as
    /// they are: changing those afterwards would leave them behind.
    fn engine_keys_only(&self, what: &str) {
        let wrapped = !std::ptr::addr_eq(Arc::as_ptr(&self.keys), Arc::as_ptr(&self.client_keys));
        assert!(!wrapped, "{what} comes before with_key_source");
    }

    /// The usage meter.
    pub fn usage(&self) -> &Arc<usage::Meter> {
        &self.usage
    }

    /// Who waits where: the queues and the search pools.
    pub fn admission(&self) -> &admission::Admission {
        &self.admission
    }

    /// At most this many searches at once.
    pub fn workers(&self) -> usize {
        self.admission.workers()
    }

    pub fn with_usage_dir(mut self, path: Option<std::path::PathBuf>) -> Result<App> {
        self.engine_keys_only("with_usage_dir");
        self.usage = usage::Meter::open(path)?;
        Ok(self)
    }

    /// Sets the daily cap on distinct managed-key identities tracked by the
    /// usage meter.
    pub fn with_max_tracked_daily_ids(self, max: usize) -> App {
        self.usage.set_max_tracked_daily_ids(max);
        self
    }

    /// A built-in profile's model by mode and id (`bike`, `safer`), for
    /// the server's own uses: warming, transit's transfers, tests.
    pub(crate) fn builtin(&self, mode: &str, profile: &str) -> Params {
        street::resolve(mode, profile, None, Default::default(), street::Endpoint::Route, self.walk_params.as_ref())
            .expect("a built-in profile")
            .params
    }

    /// The first map's model for a built-in (tests).
    #[cfg(test)]
    fn metric(&self, mode: &str, profile: &str) -> Arc<Metric<'static>> {
        self.maps[0].metric(&self.builtin(mode, profile))
    }

    /// Works out the bike profiles' weights on each map that keeps them, and
    /// prepares health with its first page-residency sample.
    pub fn warm(&self) {
        for map in self.maps.iter().filter(|m| !m.lazy_weights) {
            for (profile, _, _) in sidewinder_core::preferences::builtin_ids("bike").iter().filter(|(id, _, _)| *id != "blank") {
                map.metric(&self.builtin("bike", profile));
            }
        }
        self.health_cache();
        self.coverage_cache();
    }

    /// The map each leg goes on. One map for the whole trip when one has every point, the one
    /// whose own area holds the start first; otherwise, for each leg, the map
    /// whose own area holds its start and that has its end, or else the one
    /// whose own area holds its end and that has its start. Off the map when
    /// a leg has neither.
    fn plan(&self, points: &[[f64; 2]]) -> Result<Vec<&Map>, Problem> {
        let all = |m: &&Map| points.iter().all(|&p| m.holds(p));
        let whole = self.maps.iter().filter(all).find(|m| m.owns(points[0])).or_else(|| self.maps.iter().find(all));
        if let Some(map) = whole {
            return Ok(vec![map; points.len().saturating_sub(1).max(1)]);
        }
        points.windows(2).map(|w| self.map_for(w[0], w[1]).ok_or_else(off_map)).collect()
    }

    fn map_for(&self, a: [f64; 2], b: [f64; 2]) -> Option<&Map> {
        self.maps
            .iter()
            .find(|m| m.owns(a) && m.holds(b))
            .or_else(|| self.maps.iter().find(|m| m.owns(b) && m.holds(a)))
    }

    /// Every answer's `meta` (docs/API.md, "Meta"): the engine and its
    /// version, how long the answer took, how much searching it did (`work`,
    /// where a search ran), and the road maps it used, each once, in order.
    pub(crate) fn meta(&self, started: Instant, work: Option<usize>, maps: &[&Map]) -> Value {
        let mut out = json!({
            "engine": "sidewinder",
            "version": env!("CARGO_PKG_VERSION"),
            "ms": (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
        });
        if let Some(work) = work {
            out["work"] = json!(work);
        }
        let mut used: Vec<&Map> = Vec::new();
        for m in maps {
            if !used.iter().any(|u| std::ptr::eq(*u, *m)) {
                used.push(m);
            }
        }
        if !used.is_empty() {
            out["maps"] = json!(used.iter().map(|m| m.stamp()).collect::<Vec<_>>());
        }
        out
    }

    /// Typed equivalent of `meta` for zero-DOM `/v1/route` serialization.
    pub(crate) fn meta_typed<'a>(&self, started: Instant, work: Option<usize>, maps: &[&'a Map]) -> shape::ShapedMeta<'a> {
        let mut used: Vec<&'a Map> = Vec::new();
        for &m in maps {
            if !used.iter().any(|&u| std::ptr::eq(u, m)) {
                used.push(m);
            }
        }
        let stamps = (!used.is_empty()).then(|| {
            used.iter()
                .map(|m| shape::MapStamp {
                    region: &m.region,
                    built_at: m.built_at.as_deref(),
                    osm_as_of: &m.osm_as_of,
                })
                .collect()
        });
        shape::ShapedMeta {
            engine: "sidewinder",
            version: env!("CARGO_PKG_VERSION"),
            ms: (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
            work,
            maps: stamps,
            detour_cap_skipped: None,
            places: None,
            places_error: None,
            extra: serde_json::Map::new(),
        }
    }
}

fn stopped(reason: SearchStopped) -> Problem {
    match reason {
        SearchStopped::Exhausted => Problem::new(
            422,
            "search_exhausted",
            "The search reached its work limit. Try fewer points or a smaller time limit.",
        ),
        SearchStopped::Cancelled => Problem::new(408, "cancelled", "The request was cancelled."),
    }
}

fn off_map() -> Problem {
    Problem::new(422, "off_map", NO_MAP)
}

#[derive(Clone)]
struct ProblemCode(&'static str);

fn answer(r: Result<Value, Problem>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(p) => {
            let status = StatusCode::from_u16(p.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let body = match p.reason {
                Some(reason) => json!({"code": p.code, "reason": reason, "message": p.message}),
                None => json!({"code": p.code, "message": p.message}),
            };
            let mut response = (status, Json(body)).into_response();
            response.extensions_mut().insert(ProblemCode(p.code));
            response
        }
    }
}

pub(crate) fn answer_bytes(r: Result<Vec<u8>, Problem>) -> Response {
    match r {
        Ok(bytes) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"))],
            bytes,
        )
            .into_response(),
        Err(p) => answer(Err(p)),
    }
}

fn busy() -> Problem {
    Problem::new(503, "busy", "Routing is busy right now. Try again in a minute.").with_reason(Problem::REASON_QUEUE)
}

fn unreadable(e: JsonRejection) -> Response {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return answer(Err(Problem::new(413, "too_large", "Requests can be up to 1 MB.")));
    }
    answer(Err(Problem::bad(format!("Couldn't read that request: {}", e.body_text()))))
}

/// Whether `map` was built with elevation data (metadata `"elevation"` is a
/// non-empty string other than `"none"`).
pub(crate) fn map_has_elevation(map: &Map) -> bool {
    map.g
        .meta()
        .get("elevation")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
}

/// Map attribution for endpoints that report elevation: credits Copernicus DEM
/// only when at least one consulted map carries elevation data.
pub(crate) fn elevation_attribution(maps: &[&Map]) -> Value {
    elevation_attribution_ref(maps).clone()
}

pub(crate) fn elevation_attribution_ref(maps: &[&Map]) -> &'static Value {
    if maps.iter().any(|m| map_has_elevation(m)) {
        &sidewinder_core::credit::ELEVATION
    } else {
        &sidewinder_core::credit::MAP
    }
}

/// A request body as JSON, or the response refusing it.
fn json_body(body: Result<Json<Value>, JsonRejection>) -> Result<Value, Box<Response>> {
    body.map(|Json(v)| v).map_err(|e| Box::new(unreadable(e)))
}

/// A request read and its street choice resolved, with the features its
/// street choice uses (`preferences`, `modifiers`: `gates::street_uses`), or
/// the response refusing it. The caller checks the gates with its own.
fn read_body<B: street::Request>(app: &App, body: Result<Json<Value>, JsonRejection>) -> Result<(B, Vec<gates::Capability>), Box<Response>> {
    let body = json_body(body)?;
    let uses = gates::street_uses(&body);
    let read = street::read_tuned(body, app.walk_params.as_ref()).map_err(|p| Box::new(answer(Err(p))))?;
    Ok((read, uses))
}

/// `read_body` with its gates checked, for a request that has no request
/// gate of its own.
fn read_gated<B: street::Request>(app: &App, grant: &gates::Grant, body: Result<Json<Value>, JsonRejection>) -> Result<B, Box<Response>> {
    let (read, uses) = read_body(app, body)?;
    gates::check(app, grant, &uses)?;
    Ok(read)
}

/// The keyed routes as they're built, with each endpoint's declaration: the
/// key check finds a request's by its matched route, and `paths::public` lists them.
pub(crate) struct Routes {
    router: Router<Arc<App>>,
    endpoints: Vec<Endpoint>,
}

impl Routes {
    pub(crate) fn new() -> Routes {
        Routes {
            router: Router::new(),
            endpoints: Vec::new(),
        }
    }

    /// The routes alone, undeclared (tests that mount a family bare).
    #[cfg(test)]
    pub(crate) fn into_router(self) -> Router<Arc<App>> {
        self.router
    }

    /// Mounts `handler` at the endpoint's path, and declares it.
    pub(crate) fn route(mut self, endpoint: Endpoint, handler: axum::routing::MethodRouter<Arc<App>>) -> Routes {
        self.router = self.router.route(endpoint.path, handler);
        self.endpoints.push(endpoint);
        self
    }
}

/// Every keyed endpoint this server mounts: the engine's, transit's with
/// `--transit`, then each mounted family's in mount order.
fn keyed_routes(app: &App) -> Routes {
    use gates::Capability;
    let endpoint = |path| Endpoint::new(path, admission::ROUTING);
    let keyed = Routes::new()
        .route(endpoint(paths::COVERAGE).get().optional_key(), get(coverage::coverage_handler))
        .route(endpoint(paths::ROUTE), post(route::route_handler))
        .route(endpoint(paths::COMPARE), post(compare::handler))
        .route(endpoint(paths::TRADEOFFS), post(tradeoffs::handler))
        .route(endpoint(paths::JOURNEY), post(journey::handler))
        .route(endpoint(paths::SNAP), post(snap::snap_handler))
        .route(endpoint(paths::LOOP).gated(Capability::LOOP), post(loops::handler))
        .route(endpoint(paths::SKETCH).gated(Capability::SKETCH), post(sketch::handler))
        .route(endpoint(paths::DETOURS).gated(Capability::DETOURS), post(detours::detours_handler))
        .route(endpoint(paths::MATRIX).gated(Capability::MATRIX), post(matrix::matrix_handler))
        .route(endpoint(paths::ANNOTATE).gated(Capability::ANNOTATE), post(annotate::handler))
        .route(endpoint(paths::ISOCHRONE).gated(Capability::ISOCHRONE), post(isochrone::handler))
        .route(endpoint(paths::CORRIDORS).gated(Capability::ISOCHRONE), post(corridors::handler))
        .route(endpoint(paths::PREPARE), post(profiles::prepare_handler));
    // Transit: with --transit, which loads the maps' timetables.
    let keyed = if app.transit { transit::routes(keyed) } else { keyed };
    app.families
        .iter()
        .flat_map(|f| &f.routes)
        .fold(keyed, |keyed, (endpoint, handler)| keyed.route(*endpoint, handler.clone()))
}

/// The keyed endpoints this server mounts, as declared.
pub fn endpoints(app: &App) -> Vec<Endpoint> {
    keyed_routes(app).endpoints
}

pub fn router(app: Arc<App>) -> Router {
    // Initialization may scan coverage and query page residency. It must
    // finish before any request can enter the async handlers.
    app.health_cache();
    app.coverage_cache();
    if app.keys.open() {
        eprintln!("WARNING: NO API KEYS CONFIGURED; POST requests are open to anyone.");
    }
    let Routes { router: keyed, endpoints } = keyed_routes(&app);
    // Every endpoint waits in a queue that's registered, or the server
    // doesn't start: a request never meets an unknown queue.
    for e in &endpoints {
        assert!(app.admission.has_queue(e.queue), "{} waits in {}, which isn't registered", e.path, e.queue);
        assert!(
            !e.optional_key || !e.metered(),
            "{} sets optional_key on a metered endpoint (only unmetered GETs may be optional_key)",
            e.path
        );
    }
    // One endpoint a path: axum would merge two on one path, and the key
    // check would find only one's declaration.
    let mut by_path = HashMap::new();
    for e in endpoints {
        assert!(by_path.insert(e.path, e).is_none(), "{} is declared twice", e.path);
    }
    let keyed_state = admission::Keyed {
        app: app.clone(),
        endpoints: Arc::new(by_path),
    };
    let method_not_allowed = || async {
        answer(Err(Problem::new(
            405,
            "method_not_allowed",
            "Couldn't read that request: method not allowed for this endpoint.",
        )))
    };
    // Every route is added before the 405 fallback; `require_key` enforces
    // auth and per-endpoint allowed methods first (with an accurate `Allow`
    // header), leaving `keyed`'s fallback wrapped as a safety net while the
    // outer fallback covers `/v1/health` with JSON + `Allow`.
    let keyed = keyed
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(keyed_state, admission::require_key));
    let mut app_router = Router::new()
        .merge(keyed)
        .route(paths::HEALTH, get(health::health_handler).options(origins::health_preflight));
    if app.explore {
        app_router = app_router
            .route("/", get(explore::handler))
            .route("/explore", get(explore::handler))
            .route("/demo", get(explore::handler));
    }
    app_router
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(|| async { answer(Err(Problem::new(404, "not_found", "There's no such endpoint."))) })
        .layer(middleware::from_fn_with_state(app.clone(), admission::check_open_host))
        .with_state(app)
}

pub async fn serve(mut app: App, host: &str, port: u16) -> Result<()> {
    if app.walk_params.is_some() {
        walk_tuning::check_host(host)?;
    }
    app = app.with_bind_host(host);
    let tcp = tokio::net::TcpListener::bind((host, port)).await?;
    let addr = tcp.local_addr()?;
    eprintln!("Sidewinder listening on {host}:{}", addr.port());
    if app.explore {
        let url = match host {
            "0.0.0.0" | "::" | "[::]" => format!("http://127.0.0.1:{}/", addr.port()),
            h if h.contains(':') && !h.starts_with('[') => format!("http://[{h}]:{}/", addr.port()),
            other => format!("http://{other}:{}/", addr.port()),
        };
        eprintln!("Explore UI: {url}");
    }
    serve_listener(app, tcp).await
}

/// Serve `app` on an already-bound TCP listener until asked to stop.
pub async fn serve_listener(app: App, tcp: tokio::net::TcpListener) -> Result<()> {
    let health = app.health_cache().clone();
    let listener = http_timeout::TimedListener::new(tcp);
    let _resident_refresh = health::Refresher::start(health)?;
    // On graceful shutdown, drain in-flight requests cleanly before exiting.
    let app = Arc::new(app);
    if !app.usage.persistent() {
        eprintln!("No usage directory: usage is in memory only; daily quotas count from startup.");
    }
    let (reload, flush) = maintenance(app.clone());
    let looked = family_upkeep(app.clone());
    let docks = share::upkeep(app.clone());
    let result = axum::serve(listener, router(app.clone())).with_graceful_shutdown(asked_to_stop()).await;
    // A customization stops at its next level; its file is deleted.
    if let Some(runner) = &app.customizer {
        let runner = runner.clone();
        let _ = tokio::task::spawn_blocking(move || runner.shutdown(Duration::from_secs(5))).await;
    }
    reload.abort();
    looked.abort();
    docks.abort();
    flush.abort();
    let _ = tokio::join!(reload, flush, looked, docks);
    drain_usage(&app.usage, Duration::from_secs(10)).await;
    result?;
    eprintln!("stopped");
    Ok(())
}

// Disconnected searches may still be winding down on blocking threads.
async fn drain_usage(usage: &usage::Meter, limit: Duration) {
    let _ = tokio::time::timeout(limit, async {
        while usage.active() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if usage.flush().is_err() {
        eprintln!("Usage flush failed.");
    }
}

// Separate timers keep a slow disk flush from delaying credential reloads.
/// Each mounted family's upkeep, every two seconds off the async threads, one
/// family after another, so health follows reloads without blocking requests.
fn family_upkeep(app: Arc<App>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            for family in app.families.iter().map(|f| f.family.clone()) {
                let _ = tokio::task::spawn_blocking(move || family.upkeep()).await;
            }
        }
    })
}

/// The key reload (every five seconds) and the usage flush (every minute).
#[doc(hidden)]
pub fn maintenance(app: Arc<App>) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let reload_app = app.clone();
    let reload = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            let app = reload_app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                app.keys.reload(&app.usage);
            })
            .await;
        }
    });
    let flush = tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(60), Duration::from_secs(60));
        loop {
            tick.tick().await;
            let app = app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if app.usage.flush().is_err() {
                    eprintln!("Usage flush failed.");
                }
            })
            .await;
        }
    });
    (reload, flush)
}

/// When systemd (SIGTERM) or a terminal (Ctrl-C) asks the server to stop.
async fn asked_to_stop() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rider_messages_are_unchanged_since_0_22_4() {
        assert_eq!(NOT_NEAR, "One of those points isn't near a street or path. Try moving it.");
        assert_eq!(NO_WAY, "There's no way through between those points.");
        assert_eq!(too_far("bike"), "That's too far to plan by bike.");
        assert_eq!(too_far("walk"), "That's too far to plan on foot.");
        assert_eq!(
            DISCONNECTED_MAPS,
            "The route can't go on from that stop: two regions' streets are more than 50 m apart there. Try moving the stop."
        );
    }

    #[tokio::test]
    async fn problem_reason_serializes_beside_code_only_when_set() {
        let plain = Problem::new(400, "bad_request", "Bad.");
        assert_eq!(plain.to_string(), "400 bad_request: Bad.");
        let res = answer(Err(plain));
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body, json!({"code": "bad_request", "message": "Bad."}));

        for reason in [Problem::REASON_QUEUE, Problem::REASON_LOOKUP, Problem::REASON_TIMEOUT] {
            let p = Problem::new(503, "busy", "Busy.").with_reason(reason);
            assert_eq!(p.to_string(), format!("503 busy ({reason}): Busy."));
            let res = answer(Err(p));
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(res.extensions().get::<ProblemCode>().map(|c| c.0), Some("busy"));
            let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(body, json!({"code": "busy", "reason": reason, "message": "Busy."}));
        }
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use axum::body::{Bytes, HttpBody};
    use std::convert::Infallible;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    pub(crate) struct Temp(pub(crate) PathBuf);
    impl Temp {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!("sidewinder-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        pub(crate) fn store(&self) -> PathBuf {
            self.0.join("clients.json")
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn fixture_graph() -> &'static Graph {
        static G: OnceLock<&'static Graph> = OnceLock::new();
        G.get_or_init(|| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
            let extract = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
            Box::leak(Box::new(sidewinder_build::build(extract, None).unwrap().0))
        })
    }

    pub(crate) fn fixture_app() -> Arc<App> {
        Arc::new(App::new(fixture_graph()).with_workers(1).with_keys(vec!["fixture-secret".into()]))
    }

    pub(crate) struct UnreadBody;
    impl HttpBody for UnreadBody {
        type Data = Bytes;
        type Error = Infallible;
        fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
            panic!("request body read before authentication or for a non-body endpoint")
        }
    }
}

// The town reaches core's test networks as `crate::support`.
#[cfg(any(test, feature = "test-support"))]
use sidewinder_core::test_support as support;
/// A town for tests, with its hierarchy: this crate's, and with the
/// `test-support` feature, those of crates built on the server.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[path = "../tests/support/town.rs"]
pub mod town;
