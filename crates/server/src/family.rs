//! Endpoint families: sets of extension endpoints with their own state,
//! mounted on the server. A family shares the server's admission (its keys,
//! limits and queues), its errors, its health and its upkeep.
//!
//! A family's handlers take `State<Arc<App>>` for the server, and their own
//! state from an `Extension` layered on the family's routes.
//!
//! This module defines the server's extension surface for mounted families.

use crate::admission::Admission;
use crate::{App, Map};
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use axum::routing::MethodRouter;
use serde_json::Value;
use sidewinder_core::search::SearchControl;
use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::OwnedSemaphorePermit;

// Errors, as every endpoint answers them.
pub use crate::Problem;
/// Words for a point that isn't a [lng, lat].
pub const NOT_A_POINT: &str = crate::NOT_A_POINT;

/// An answer, or the problem refusing it, as JSON.
pub fn answer(r: Result<Value, Problem>) -> Response {
    crate::answer(r)
}

/// A request body as JSON, or the response refusing it.
pub fn json_body(body: Result<Json<Value>, JsonRejection>) -> Result<Value, Box<Response>> {
    crate::json_body(body)
}

/// The response refusing a body that isn't JSON, or is too large.
pub fn unreadable(e: JsonRejection) -> Response {
    crate::unreadable(e)
}

// Admission: what a request's key may use, and the queues.
pub use crate::admission::{AllowedMethod, Endpoint, QueueKind, charge_extra_quota, take_admitted};
pub use crate::gates::{Capability, Grant, Size, street_uses, street_uses_in};

/// Whether `grant` may use `uses`: the first closed one's 403.
pub fn check(app: &App, grant: &Grant, uses: &[Capability]) -> Result<(), Box<Response>> {
    crate::gates::check(app, grant, uses)
}

/// A place in a queue, without waiting: for a handler that takes a second
/// queue once its body says so.
pub fn try_queue(app: &App, name: &str) -> Option<OwnedSemaphorePermit> {
    app.admission.try_queue(name)
}

/// A search within the server's pools, by `wait` from `started`.
pub async fn search(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static,
) -> Result<Value, Problem> {
    search_for(app, what, started, wait, false, f).await
}

/// A search within the server's pools, taking the car pool when `car` is true.
pub async fn search_for(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    car: bool,
    f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static,
) -> Result<Value, Problem> {
    crate::admission::search_within_limits(app, what, started, wait, car, f).await
}

/// How long a search waits for the server's pools.
pub const SEARCH_WAIT: Duration = crate::QUEUE_WAIT;

// Every answer's meta and credits.
/// `meta`: the engine, its version, how long, how much work, the maps used.
pub fn meta(app: &App, started: Instant, work: Option<usize>, maps: &[&Map]) -> Value {
    app.meta(started, work, maps)
}
pub use sidewinder_core::credit;

// For along's detours and mounted families running routes.
pub use crate::detours::DEFAULT_MAX_EXTRA_S;
pub use crate::street::{Endpoint as StreetEndpoint, choice};
pub use crate::{DetoursBody, RouteBody};

/// What a detours search answers.
pub fn detours(app: &App, body: &DetoursBody, control: &SearchControl) -> Result<Value, Problem> {
    app.detours_controlled(body, control)
}

/// What a route search answers.
pub fn route(app: &App, body: &RouteBody, control: &SearchControl) -> Result<Value, Problem> {
    app.route_controlled(body, control)
}

/// A street search's log line: the endpoint, the choice, how many points.
pub fn log_line(endpoint: &str, street: &sidewinder_core::preferences::Resolved, count: usize) -> String {
    crate::street::log_line(endpoint, street, count)
}

// Usage, health and coverage.
pub use crate::clients::Access;
pub use crate::coverage::{CoveragePoint, CoverageRegions};
pub use crate::health::{Blocks, Place};
pub use crate::usage::{ExtraQuotaGuard, Label};

// Where a trip ends: a mode's snap with a street preferred.
pub use crate::trip_end::{PREFERRED_STREET_M, Prefer, TripEnd};

/// A mode's built-in street choice, as a route takes it when the request
/// names only the mode (`walk`, `bike` or `car`), with the server's walking
/// tuning: what `App::trip_end` is asked with for a mode alone.
pub fn mode_choice(app: &App, mode: &str) -> Result<sidewinder_core::preferences::Resolved, Problem> {
    let mut v = serde_json::Map::new();
    v.insert("mode".into(), Value::String(mode.into()));
    crate::street::choice(&mut v, crate::street::Endpoint::Route, app.walk_params())
}

/// Whether `grant` may drive: the capability a car request uses, or the
/// response refusing it (`There's no car mode.`), as the engine's own
/// endpoints say it.
pub fn driving(app: &App, grant: &Grant) -> Result<Option<Capability>, Box<Response>> {
    crate::gates::driving(app, grant)
}

// What a route reads of places.
pub use crate::place_source::{Along, AlongAsk, Found, OpenFilter, Passable, PlaceSource, validate_open_at};

// Where a stop given by `ref` is looked up.
pub use crate::refs::{LookedUp, Lookup, MAX_REF_CHARS, Named, RefSource, StreetTest};

/// A set of endpoints with their own state.
pub trait Family: Any + Send + Sync {
    /// Its queues and endpoints, registered once, before the router is built.
    fn mount(self: Arc<Self>, m: &mut Mount);
    /// Its health blocks, from what it last published: never opens or waits.
    fn health(&self, _internal: bool, _blocks: &mut Blocks) {}
    /// Its point coverage block for `GET /v1/coverage?at=lng,lat`, from what
    /// it last published: never opens, waits, or touches disk.
    fn coverage_point(&self, _access: Access, _at: [f64; 2], _blocks: &mut CoveragePoint) {}
    /// Its per-region coverage blocks for `GET /v1/coverage` and
    /// `GET /v1/coverage?region=<name>`, from what it last published: never
    /// opens, waits, or touches disk. When `region` is `Some(name)`, only that
    /// region needs to be populated (call `blocks.declare` when active so
    /// uncovered regions still report `{"available": false}`).
    fn coverage_regions(&self, _access: Access, _region: Option<&str>, _blocks: &mut CoverageRegions) {}
    /// Every two seconds, off the async threads (`places_upkeep`).
    fn upkeep(&self) {}
}

/// What a family registers when it's mounted: its queues, and its endpoints
/// with their handlers.
pub struct Mount<'a> {
    admission: &'a mut Admission,
    routes: Vec<(Endpoint, MethodRouter<Arc<App>>)>,
}

impl Mount<'_> {
    /// A queue of `size` its endpoints wait in, by name, and the 503 a full
    /// one answers.
    pub fn queue(&mut self, name: &'static str, size: usize, kind: QueueKind, busy: fn() -> Problem) {
        self.admission.register(name, size, kind, busy);
    }

    /// An endpoint and its handler.
    pub fn route(&mut self, endpoint: Endpoint, handler: MethodRouter<Arc<App>>) {
        self.routes.push((endpoint, handler));
    }
}

/// A family as it's mounted: the family, and its routes.
pub(crate) struct Mounted {
    pub(crate) family: Arc<dyn Family>,
    pub(crate) routes: Vec<(Endpoint, MethodRouter<Arc<App>>)>,
}

impl App {
    /// Mounts a family: its queues now, its routes in the router after the
    /// engine's, in the order families are mounted. Mounting a family of a
    /// type already mounted replaces it, in its place.
    pub fn mount(mut self, family: Arc<dyn Family>) -> App {
        let mut m = Mount {
            admission: &mut self.admission,
            routes: Vec::new(),
        };
        family.clone().mount(&mut m);
        let mounted = Mounted { routes: m.routes, family };
        let kind = Any::type_id(&*mounted.family);
        match self.families.iter_mut().find(|f| Any::type_id(&*f.family) == kind) {
            Some(f) => *f = mounted,
            None => self.families.push(mounted),
        }
        self
    }

    /// The mounted family of type `T`.
    pub fn family<T: Family>(&self) -> Option<Arc<T>> {
        self.families.iter().find_map(|f| {
            let any: Arc<dyn Any + Send + Sync> = f.family.clone();
            any.downcast::<T>().ok()
        })
    }
}
