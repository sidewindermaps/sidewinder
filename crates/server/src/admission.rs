//! Who may ask, and when: keys and plans, usage metering, the queues and
//! search pools (`Admission`), the upload deadline, and running a request on
//! a search thread within the server's limits. Every keyed endpoint passes
//! through here.

use crate::gates::{Capability, Size};
use crate::{App, MAX_BODY_BYTES, Problem, ProblemCode, QUEUE_WAIT, answer, busy, clients, gates, isochrone, usage};
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;
use sidewinder_core::search::SearchControl;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use subtle::{Choice, ConstantTimeEq};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The routing queue's name: every engine endpoint's.
pub const ROUTING: &str = "routing";

/// What kind of queue an endpoint waits in: routing's, or a search's
/// (interactive lookups and map tiles). A search counts in a key's second
/// rate bucket and skips shared routing concurrency pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    Routing,
    Search,
}

/// The HTTP method a keyed endpoint accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowedMethod {
    Post,
    Get,
}

impl AllowedMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Get => "GET",
        }
    }

    pub fn matches(self, method: &Method) -> bool {
        match self {
            Self::Post => *method == Method::POST,
            Self::Get => *method == Method::GET,
        }
    }
}

/// An endpoint, as it's mounted: the route as axum matches it, usage's name
/// for it, the queue it waits in, its endpoint gate, its accepted HTTP method,
/// whether GET requests are metered and queued, and whether anonymous callers
/// may reach it on a keyed server for public metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub path: &'static str,
    /// Usage's name: the path, or a shared label for parameterised routes.
    pub label: &'static str,
    /// Its queue, by name (for example `routing`).
    pub queue: &'static str,
    /// The capability a key's plan needs to use it at all.
    pub capability: Option<Capability>,
    /// Whether GET requests on this endpoint are metered, rate-limited and queued.
    pub counted_gets: bool,
    /// The HTTP method this endpoint accepts (`POST` by default).
    pub method: AllowedMethod,
    /// Whether callers on a keyed server may omit `Authorization` to read
    /// public-audience metadata (only valid on unmetered GET endpoints).
    pub optional_key: bool,
}

impl Endpoint {
    /// A POST endpoint at `path`, waiting in `queue`, counted under its path.
    pub const fn new(path: &'static str, queue: &'static str) -> Endpoint {
        Endpoint {
            path,
            label: path,
            queue,
            capability: None,
            counted_gets: false,
            method: AllowedMethod::Post,
            optional_key: false,
        }
    }
    pub const fn gated(self, capability: Capability) -> Endpoint {
        Endpoint {
            capability: Some(capability),
            ..self
        }
    }
    pub const fn labelled(self, label: &'static str) -> Endpoint {
        Endpoint { label, ..self }
    }
    /// Marks this endpoint as an unmetered GET endpoint.
    pub const fn get(self) -> Endpoint {
        Endpoint {
            method: AllowedMethod::Get,
            ..self
        }
    }
    /// Marks this endpoint as a metered, queued GET endpoint.
    pub const fn counting_gets(self) -> Endpoint {
        Endpoint {
            counted_gets: true,
            method: AllowedMethod::Get,
            ..self
        }
    }
    /// Allows callers on a keyed server to omit `Authorization` and receive a
    /// `Grant::public` audience. For unmetered `GET` metadata endpoints only.
    pub const fn optional_key(self) -> Endpoint {
        Endpoint { optional_key: true, ..self }
    }
    /// Whether `method` is accepted by this endpoint.
    pub fn allows(&self, method: &Method) -> bool {
        self.method.matches(method)
    }
    /// Whether accepted requests on this endpoint are metered and queued.
    pub const fn metered(&self) -> bool {
        matches!(self.method, AllowedMethod::Post) || self.counted_gets
    }
}

/// A queue: requests admitted at once, taken without waiting before the
/// body is read; full, it answers its family's 503.
struct Queue {
    semaphore: Arc<Semaphore>,
    kind: QueueKind,
    busy: fn() -> Problem,
}

/// Who waits where: every queue a request can be admitted to, by name, and the
/// search pools a request waits in until its deadline. The engine registers
/// `routing`; mounted families register theirs. A family's own workers stay
/// its own: they're how it runs work it has already admitted.
pub struct Admission {
    queues: HashMap<&'static str, Queue>,
    /// The search workers: searches that may run at once, one a hardware thread.
    pub search: Arc<Semaphore>,
    /// Drives admitted before competing for a search worker: a sixth of
    /// them (at least one), or `--car-workers`.
    pub car: Arc<Semaphore>,
    /// Isochrones at once: a third of the workers (`isochrone::slots`).
    pub isochrone: Arc<Semaphore>,
    /// Concurrent in-flight HTTP request body uploads buffered before acquiring
    /// a routing/family queue permit so slow-POST uploads cannot starve queues.
    upload: Arc<Semaphore>,
    workers: usize,
    /// Serializes helper-borrowing bursts so concurrent `try_helper`/`try_helpers`
    /// calls never transiently withdraw multiple reserve slices at once.
    /// Primary `acquire_owned` requests never lock this mutex.
    helper_gate: Mutex<()>,
    /// How long a request body may take to arrive, from the request's
    /// arrival (`UPLOAD_WAIT`; a test shortens it instead of waiting it out).
    pub(crate) upload_wait: Duration,
}

impl Admission {
    /// The engine's queue and pools for `workers` searches at once.
    pub(crate) fn new(workers: usize) -> Admission {
        let mut a = Admission {
            queues: HashMap::new(),
            search: Arc::new(Semaphore::new(1)),
            car: Arc::new(Semaphore::new(1)),
            isochrone: Arc::new(Semaphore::new(1)),
            upload: Arc::new(Semaphore::new(64)),
            workers: 1,
            helper_gate: Mutex::new(()),
            upload_wait: UPLOAD_WAIT,
        };
        a.set_workers(workers);
        a
    }

    /// At most `n` searches at once: the routing queue is twice that, the
    /// isochrone slots a third and the car slots a sixth (at least one each).
    pub(crate) fn set_workers(&mut self, n: usize) {
        let n = n.max(1);
        self.workers = n;
        self.search = Arc::new(Semaphore::new(n));
        self.isochrone = isochrone::slots(n);
        self.car = Arc::new(Semaphore::new((n / 6).max(1)));
        self.upload = Arc::new(Semaphore::new((n * 16).max(64)));
        self.register(ROUTING, n * 2, QueueKind::Routing, busy);
    }

    /// At most `n` drives at once, within the search workers.
    pub(crate) fn set_car_workers(&mut self, n: usize) {
        self.car = Arc::new(Semaphore::new(n.max(1)));
    }

    pub fn workers(&self) -> usize {
        self.workers
    }

    /// A queue of `size`, by name (again replaces it).
    pub(crate) fn register(&mut self, name: &'static str, size: usize, kind: QueueKind, busy: fn() -> Problem) {
        self.queues.insert(
            name,
            Queue {
                semaphore: Arc::new(Semaphore::new(size)),
                kind,
                busy,
            },
        );
    }

    fn named(&self, name: &str) -> &Queue {
        self.queues.get(name).unwrap_or_else(|| panic!("no queue called {name}"))
    }

    /// Whether a registered queue is there.
    pub fn has_queue(&self, name: &str) -> bool {
        self.queues.contains_key(name)
    }

    /// A queue's kind: routing's, or a search's.
    pub fn kind(&self, name: &str) -> QueueKind {
        self.named(name).kind
    }

    /// A queue's semaphore (tests that fill or count it).
    pub fn queue(&self, name: &str) -> &Arc<Semaphore> {
        &self.named(name).semaphore
    }

    fn queue_busy(q: &Queue) -> Problem {
        let p = (q.busy)();
        if p.code == "busy" && p.reason.is_none() {
            p.with_reason(Problem::REASON_QUEUE)
        } else {
            p
        }
    }

    /// Fast pre-upload check: rejects immediately without reading a request body
    /// if the destination queue is already full.
    pub(crate) fn check_queue_available(&self, name: &str) -> Result<(), Problem> {
        let q = self.named(name);
        if q.semaphore.available_permits() == 0 {
            Err(Self::queue_busy(q))
        } else {
            Ok(())
        }
    }

    /// Acquires an upload-buffering slot (separate from queue permits so slow
    /// uploads cannot hold `ROUTING` slots while still bounding upload RAM).
    pub(crate) fn admit_upload(&self, name: &str) -> Result<OwnedSemaphorePermit, Problem> {
        let q = self.named(name);
        self.upload.clone().try_acquire_owned().map_err(|_| Self::queue_busy(q))
    }

    /// A place in a queue, without waiting, or its family's 503.
    pub(crate) fn admit(&self, name: &str) -> Result<OwnedSemaphorePermit, Problem> {
        let q = self.named(name);
        q.semaphore.clone().try_acquire_owned().map_err(|_| Self::queue_busy(q))
    }

    /// A place in a queue, without waiting: for a handler that takes a
    /// second queue once its body says so, or a family's work given no place.
    pub fn try_queue(&self, name: &str) -> Option<OwnedSemaphorePermit> {
        self.named(name).semaphore.clone().try_acquire_owned().ok()
    }

    /// Idle search workers kept free for incoming primary requests rather than
    /// lent as helpers. Small pools (`< 4` workers) keep 0 so 2–3 worker pools
    /// can still lend helpers; larger pools reserve a third of their workers
    /// (at least 1) so helper bursts never drain the last search slot and queue
    /// short routes while an idle server can still lend full helper concurrency.
    pub fn helper_reserve(&self) -> usize {
        if self.workers < 4 { 0 } else { (self.workers / 3).max(1) }
    }

    /// A search worker idle now, lent to a running request for part of its
    /// own work (`App::join`) until the permit is dropped; None when every
    /// non-reserved worker is busy. Never waits, so no request waits on
    /// another's helpers; and never takes a worker a request is waiting for: a
    /// worker given back goes to the first request waiting, not to the pool.
    pub fn try_helper(&self) -> Option<OwnedSemaphorePermit> {
        self.try_helpers(1).pop()
    }

    /// Up to `max` idle search workers right now, without waiting, while
    /// keeping `helper_reserve()` permits free for incoming primary requests.
    /// Never takes a worker a request is waiting for; drops all permits when
    /// returned.
    pub fn try_helpers(&self, max: usize) -> Vec<OwnedSemaphorePermit> {
        let cap = max.min(self.workers);
        if cap == 0 {
            return Vec::new();
        }
        let reserve = self.helper_reserve();
        let _gate = self.helper_gate.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let avail = self.search.available_permits();
            let want = cap.min(avail.saturating_sub(reserve));
            if want == 0 {
                return Vec::new();
            }
            let Ok(need) = u32::try_from(want + reserve) else {
                return Vec::new();
            };
            let mut permit = match self.search.clone().try_acquire_many_owned(need) {
                Ok(permit) => permit,
                // A primary request acquired a permit between checking `avail`
                // and acquiring `need`; retry with the updated permit count.
                Err(tokio::sync::TryAcquireError::NoPermits) => continue,
                Err(tokio::sync::TryAcquireError::Closed) => return Vec::new(),
            };
            let mut out = Vec::with_capacity(want);
            if reserve == 0 {
                for _ in 1..want {
                    out.push(permit.split(1).expect("acquired at least want permits"));
                }
                out.push(permit);
            } else {
                for _ in 0..want {
                    out.push(permit.split(1).expect("acquired at least want permits"));
                }
                // Return the reserved permits in a single drop.
                drop(permit);
            }
            return out;
        }
    }
}

impl App {
    /// `(a(), b())`, with `a` on a helper thread while `b` runs on this one
    /// when a search worker is idle (`Admission::try_helper`), holding that
    /// worker until `a` is done. Only for work that answers the same either
    /// way: searches that share nothing, or whose shared allowance can't
    /// run out between them.
    pub(crate) fn join<A: Send, B>(&self, a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B) -> (A, B) {
        let Some(worker) = self.admission.try_helper() else {
            return (a(), b());
        };
        std::thread::scope(|s| {
            let helper = s.spawn(move || {
                let _worker = worker;
                a()
            });
            let b = b();
            match helper.join() {
                Ok(a) => (a, b),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        })
    }
}

/// The key check's state: the server, and its endpoints by route, as the
/// router was built (one exact lookup a request).
#[derive(Clone)]
pub(crate) struct Keyed {
    pub(crate) app: Arc<App>,
    pub(crate) endpoints: Arc<HashMap<&'static str, Endpoint>>,
}

/// Runs a request off the async threads once a search is free, and logs it:
/// what was asked and how it went, never where (riders' places stay out of logs).
#[doc(hidden)]
pub async fn run(app: Arc<App>, what: String, f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static) -> Response {
    run_within(app, what, queue_started(), QUEUE_WAIT, f).await
}

/// `run` for a request that arrived at `started` and has `wait` in all to get
/// a search: a wait it already spent (on an isochrone slot) is not given twice.
pub(crate) async fn run_within(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static,
) -> Response {
    run_within_limits(app, what, started, wait, false, f).await
}

/// Pre-serialized JSON bytes built inside a blocking search worker, keeping
/// large response serialization off Tokio's async reactor.
pub(crate) struct JsonBytes {
    pub bytes: Vec<u8>,
    pub distance: Option<i64>,
    pub work: Option<usize>,
}

pub(crate) async fn run_within_limits(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    car: bool,
    f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static,
) -> Response {
    answer(search_within_limits(app, what, started, wait, car, f).await)
}

pub(crate) async fn run_within_limits_bytes(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    car: bool,
    f: impl FnOnce(&App, &SearchControl) -> Result<JsonBytes, Problem> + Send + 'static,
) -> Response {
    let ms = |t: Instant| (t.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    let outcome = execute_within_limits(app, &what, started, wait, car, f).await;
    let r = match outcome {
        Executed::Admitted(r, work, tel) => {
            let suffix = tel.log_suffix();
            match &r {
                Ok(JsonBytes { distance: Some(d), .. }) => eprintln!("{what}: {d} m in {} ms", ms(started)),
                Ok(JsonBytes { work: Some(w), .. }) => eprintln!("{what}: {w} settled in {} ms", ms(started)),
                Ok(_) => eprintln!("{what}: ok in {} ms", ms(started)),
                Err(p) => eprintln!("{what}: {} {} in {} ms", p.status, p.code, ms(started)),
            }
            eprintln!("request work: {} settled", work.used());
            if !suffix.is_empty() {
                eprintln!("request telemetry: {what}{suffix}");
            }
            r.map(|jb| jb.bytes)
        }
        Executed::Busy(p) => Err(p),
    };
    crate::answer_bytes(r)
}

enum Executed<T> {
    Admitted(Result<T, Problem>, Arc<sidewinder_core::search::WorkBudget>, crate::telemetry::RequestTelemetry),
    Busy(Problem),
}

async fn execute_within_limits<T: Send + 'static>(
    app: Arc<App>,
    what: &str,
    started: Instant,
    wait: Duration,
    car: bool,
    f: impl FnOnce(&App, &SearchControl) -> Result<T, Problem> + Send + 'static,
) -> Executed<T> {
    if started.elapsed() >= wait {
        return Executed::Busy(busy());
    }
    let ms = |t: Instant| (t.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    let car_permit = if car {
        let Ok(Ok(permit)) = tokio::time::timeout_at((started + wait).into(), app.admission.car.clone().acquire_owned()).await else {
            eprintln!("{what}: busy after {} ms", ms(started));
            return Executed::Busy(busy());
        };
        Some(permit)
    } else {
        None
    };
    let Ok(Ok(permit)) = tokio::time::timeout_at((started + wait).into(), app.admission.search.clone().acquire_owned()).await else {
        eprintln!("{what}: busy after {} ms", ms(started));
        return Executed::Busy(busy());
    };
    if started.elapsed() >= wait {
        return Executed::Busy(busy());
    }
    // The request's routing queue place goes back now it has a worker: the
    // queue bounds requests waiting, not running. A family's own queue place
    // isn't this search's to give back.
    let _ = ADMITTED.try_with(|a| {
        if a.queue == ROUTING {
            a.permit.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
    });
    struct CancelOnDrop(SearchControl);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let control = SearchControl::request();
    let _cancel = CancelOnDrop(control.clone());
    let work = control.work.clone();
    let worker = app.clone();
    let metered = METERED.try_with(Clone::clone).ok();
    let (r, tel) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _car_permit = car_permit;
        // Includes failures and cancelled requests; the lease lasts until this
        // blocking work exits, even if the HTTP future has been dropped.
        struct WorkRecord<'a> {
            metered: Option<Metered>,
            control: SearchControl,
            started: Instant,
            telemetry: &'a crate::telemetry::Telemetry,
            faults_before: Option<crate::telemetry::ThreadFaults>,
            finished: bool,
        }
        impl Drop for WorkRecord<'_> {
            fn drop(&mut self) {
                let elapsed_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
                if !self.finished {
                    let faults = crate::telemetry::fault_delta(self.faults_before, crate::telemetry::thread_rusage());
                    self.telemetry.record_request(elapsed_us, faults);
                    crate::telemetry::exit_request_tt();
                }
                if let Some(m) = &self.metered {
                    m.ticket
                        .work(self.control.work.legs() as u64, self.control.work.used() as u64, elapsed_us / 1000);
                }
            }
        }
        let faults_before = crate::telemetry::thread_rusage();
        crate::telemetry::enter_request_tt();
        let mut record = WorkRecord {
            metered,
            control: control.clone(),
            started: Instant::now(),
            telemetry: &worker.telemetry,
            faults_before,
            finished: false,
        };
        let res = f(&worker, &control);
        let elapsed_us = u64::try_from(record.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let faults = crate::telemetry::fault_delta(faults_before, crate::telemetry::thread_rusage());
        let tt = crate::telemetry::take_request_tt();
        worker.telemetry.record_request(elapsed_us, faults);
        record.finished = true;
        drop(record);
        (res, crate::telemetry::RequestTelemetry { faults, tt })
    })
    .await
    .unwrap_or_else(|_| {
        (
            Err(Problem::new(500, "internal", "Couldn't get a route. Try again in a moment.")),
            crate::telemetry::RequestTelemetry::default(),
        )
    });
    Executed::Admitted(r, work, tel)
}

/// `run_within_limits`' answer before it's a response, for extension families
/// that run routing searches within the server's search pools.
#[doc(hidden)]
pub async fn search_within_limits(
    app: Arc<App>,
    what: String,
    started: Instant,
    wait: Duration,
    car: bool,
    f: impl FnOnce(&App, &SearchControl) -> Result<Value, Problem> + Send + 'static,
) -> Result<Value, Problem> {
    let ms = |t: Instant| (t.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    match execute_within_limits(app, &what, started, wait, car, f).await {
        Executed::Admitted(r, work, tel) => {
            let suffix = tel.log_suffix();
            match &r {
                Ok(v) if v.get("distance").is_some() => eprintln!("{what}: {} m in {} ms", v["distance"], ms(started)),
                Ok(v) => eprintln!("{what}: {} settled in {} ms", v["meta"]["work"], ms(started)),
                Err(p) => eprintln!("{what}: {} {} in {} ms", p.status, p.code, ms(started)),
            }
            eprintln!("request work: {} settled", work.used());
            if !suffix.is_empty() {
                eprintln!("request telemetry: {what}{suffix}");
            }
            r
        }
        Executed::Busy(p) => Err(p),
    }
}

// New keys have 256 random bits: SHA-256 is appropriate, and
// HashMap lookup timing leaks nothing useful about that unguessable space.
// Only hashes remain in memory in store mode. Legacy keys retain their old
// comparison when no store is configured.
// Keys are padded once at startup. Both bytes and lengths are compared with
// subtle; every configured key is checked, irrespective of a previous match.
pub(crate) const KEY_BYTES: usize = 1024;
pub(crate) struct PaddedKey {
    bytes: [u8; KEY_BYTES],
    len: usize,
}
impl PaddedKey {
    pub(crate) fn new(key: &[u8]) -> Self {
        let mut bytes = [0; KEY_BYTES];
        let n = key.len().min(KEY_BYTES);
        bytes[..n].copy_from_slice(&key[..n]);
        Self { bytes, len: key.len() }
    }
    pub(crate) fn same(&self, other: &Self) -> Choice {
        self.bytes.ct_eq(&other.bytes) & self.len.ct_eq(&other.len)
    }
}
#[cfg(test)]
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    bool::from(PaddedKey::new(a).same(&PaddedKey::new(b)))
}
/// A key as a request presents it: the key, trimmed, and its SHA-256 hex,
/// worked out once.
pub struct Presented<'a> {
    pub key: &'a str,
    pub digest: &'a str,
}

/// What a set of keys says of a key.
pub enum Who {
    Key(clients::Identity),
    /// Known here and refused (a revoked store key): 401, and no wrapper
    /// may look the key up in its own lists.
    Refused,
    /// Not known here: a wrapper may try its own keys.
    Unknown,
}

/// A capability a key's plan leaves out, and its name for a person.
pub struct Refusal {
    pub capability: Capability,
    pub name: String,
}

/// Who may ask, and on what terms: the extension point for API keys.
/// `ClientKeys` (`clients.rs`) by default; custom wrappers can layer external
/// key lists, feature gates, and shared concurrency pools around it.
pub trait Keys: std::any::Any + Send + Sync {
    /// The key a request presents. Called only with exactly one well-formed
    /// bearer key.
    fn identify(&self, key: &Presented) -> Who;
    /// Whether requests without a key are served (a server with no keys).
    fn open(&self) -> bool;
    /// Of the capabilities a request uses, the first its plan leaves out.
    fn refuse(&self, _who: &clients::Identity, _uses: &[Capability]) -> Option<Refusal> {
        None
    }
    /// The most of a size (`gates::Size`) a key's plan allows, when its plan
    /// caps it below the engine's own limit. None: the engine's own.
    fn most(&self, _who: &clients::Identity, _size: Size) -> Option<usize> {
        None
    }
    /// Whether any plan on this server can include a capability (driving).
    fn offers(&self, _capability: Capability) -> bool {
        false
    }
    /// Every five seconds, off the async threads.
    fn reload(&self, _meter: &usage::Meter) {}
    /// What one request on this key holds beside the server's own pools
    /// while it runs (a place in its class's pool), or the 429 if it's full.
    fn hold(&self, _who: &clients::Identity, _endpoint: &Endpoint, _kind: QueueKind) -> Result<Hold, usage::Limited> {
        Ok(Hold::none())
    }
    /// Whether `who` may be used from the request's `Origin`.
    fn check_origin<'a>(&self, who: &clients::Identity, origin: crate::origins::RequestOrigin<'a>) -> crate::origins::OriginDecision<'a> {
        crate::origins::authorize(&who.allowed_origins, origin)
    }
    /// Its blocks for health, each at its place in health's order.
    fn health(&self, _internal: bool, _blocks: &mut crate::health::Blocks) {}
}

/// Who a request's key is: exactly one `Authorization: Bearer` header, a
/// key of at most `KEY_BYTES`, known to the server's keys.
pub fn identity(app: &App, headers: &HeaderMap) -> Option<clients::Identity> {
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return None;
    }
    let key = headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?.trim();
    if key.len() > KEY_BYTES {
        return None;
    }
    let digest = clients::hash(key);
    match app.keys.identify(&Presented { key, digest: &digest }) {
        Who::Key(identity) => Some(identity),
        Who::Refused | Who::Unknown => None,
    }
}

/// What one request on a key holds beside the server's own pools while it
/// runs (`Keys::hold`), until its blocking work exits.
#[derive(Default)]
pub struct Hold(Vec<OwnedSemaphorePermit>);

impl Hold {
    pub fn none() -> Hold {
        Hold::default()
    }
    pub fn with(mut self, permit: OwnedSemaphorePermit) -> Hold {
        self.0.push(permit);
        self
    }
}

/// How long a request body may take to arrive (`Admission::upload_wait` starts here).
pub(crate) const UPLOAD_WAIT: Duration = Duration::from_secs(15);
/// The queue a request was admitted to, and its place there, until a
/// search worker (routing's) or the family's work (its own) takes it.
#[doc(hidden)]
pub struct Admitted {
    pub queued: Instant,
    pub permit: Mutex<Option<OwnedSemaphorePermit>>,
    pub queue: &'static str,
}
tokio::task_local! { #[doc(hidden)] pub static ADMITTED: Admitted; }
pub(crate) fn queue_started() -> Instant {
    ADMITTED.try_with(|a| a.queued).unwrap_or_else(|_| Instant::now())
}
/// The place the request was admitted with, for a family that holds it
/// through its work.
pub fn take_admitted() -> Option<OwnedSemaphorePermit> {
    ADMITTED.try_with(|a| a.permit.lock().unwrap_or_else(|e| e.into_inner()).take()).ok().flatten()
}

/// A handler's work before its search (a route's stops looked up), off the
/// async threads: it holds the request's place in its queue and its lease
/// on its key's limits until it exits, whether or not the client has gone,
/// as a search holds its permit. The place is then the request's again, for
/// its search to give back. None when the work panicked.
pub(crate) async fn before_search<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let place = take_admitted();
    let metered = METERED.try_with(Clone::clone).ok();
    let (place, out) = tokio::task::spawn_blocking(move || {
        let _metered = metered;
        (place, f())
    })
    .await
    .ok()?;
    let _ = ADMITTED.try_with(|a| *a.permit.lock().unwrap_or_else(|e| e.into_inner()) = place);
    Some(out)
}

/// A metered request's ticket, its lease on its key's limits, and what it
/// holds beside the server's pools, until its blocking work exits.
#[doc(hidden)]
#[derive(Clone)]
pub struct Metered {
    pub ticket: usage::Ticket,
    pub _lease: Arc<usage::Lease>,
    pub _hold: Arc<Hold>,
}
tokio::task_local! { #[doc(hidden)] pub static METERED: Metered; }

pub(crate) fn limit_response(limit: usage::Limited) -> Response {
    let mut response = answer(Err(Problem::new(429, limit.code, limit.message)));
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(limit.seconds));
    response
}

/// Reserves `extra` additional daily/monthly quota units for the current
/// metered request without consuming extra rate/burst tokens or concurrency
/// slots.
///
/// Returns a no-op guard when `extra == 0` or outside a metered request.
/// Drop the returned guard without calling [`usage::ExtraQuotaGuard::commit`]
/// to refund the reservation automatically.
pub fn charge_extra_quota(extra: u64) -> Result<usage::ExtraQuotaGuard, Box<Response>> {
    if extra == 0 {
        return Ok(usage::ExtraQuotaGuard::noop());
    }
    METERED
        .try_with(|m| m.ticket.charge_extra_quota(extra))
        .unwrap_or_else(|_| Ok(usage::ExtraQuotaGuard::noop()))
        .map_err(|limit| Box::new(limit_response(limit)))
}

pub(crate) async fn ensure_usage_day(usage: &Arc<usage::Meter>, managed: bool, day: &str) {
    if !usage.has_day(managed, day) {
        let meter = usage.clone();
        let day = day.to_owned();
        let _ = tokio::task::spawn_blocking(move || meter.ensure_day(managed, &day)).await;
    }
}

/// Validates the HTTP `Host` header on open/keyless servers to prevent DNS
/// rebinding against local `sidewinder demo` / `sidewinder serve --explore`
/// instances. Keyed servers skip this check so reverse proxies and custom
/// domains continue to work freely.
pub(crate) async fn check_open_host(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    if app.keys.open() {
        let mut hosts = req.headers().get_all(header::HOST).iter();
        if let Some(first) = hosts.next()
            && (hosts.next().is_some() || !first.to_str().ok().is_some_and(|h| crate::origins::is_allowed_open_host(h, &app.allowed_hosts)))
        {
            return crate::origins::host_not_allowed();
        }
    }
    next.run(req).await
}

pub(crate) async fn require_key(State(keyed): State<Keyed>, mut req: Request, next: Next) -> Response {
    // CORS preflight on any mounted /v1/* route: browsers never send
    // Authorization on OPTIONS preflight, so handle valid preflight before
    // authentication without reading a body or spending quota. On open servers,
    // only loopback (or explicitly configured bind/allowed) origins pass preflight.
    if req.method() == Method::OPTIONS {
        let preflight = if keyed.app.keys.open() {
            crate::origins::preflight_open(req.headers(), &keyed.app.allowed_hosts)
        } else {
            crate::origins::preflight(req.headers())
        };
        if let Some(response) = preflight {
            return response;
        }
    }
    let app = keyed.app.clone();
    let arrived = Instant::now();
    let arrival_day = usage::now();
    let auth_count = req.headers().get_all(header::AUTHORIZATION).iter().count();
    let has_auth = auth_count > 0;
    let endpoint = req.extensions().get::<MatchedPath>().and_then(|m| keyed.endpoints.get(m.as_str())).copied();
    let client = (auth_count == 1).then(|| identity(&app, req.headers())).flatten();
    let anonymous_keyed = !app.keys.open() && client.is_none();
    if auth_count > 1 || (anonymous_keyed && (has_auth || !endpoint.is_some_and(|e| e.optional_key))) {
        let day_str = usage::day(arrival_day);
        ensure_usage_day(&app.usage, false, &day_str).await;
        app.usage.unauthenticated_at(arrival_day);
        return answer(Err(Problem::new(401, "unauthorized", "That needs a key.")));
    }
    // The endpoint, as it was declared when the router was built: only
    // declared routes reach this layer.
    let Some(endpoint) = endpoint else {
        return answer(Err(Problem::new(500, "internal", "That endpoint isn't declared.")));
    };
    enum Cors {
        None,
        Echo(String),
        Public { wildcard: bool },
    }
    // Browser key origin check, before endpoint gates, metering, pools and body read.
    let req_origin = crate::origins::request_origin(req.headers());
    let cors = if let Some(client) = &client {
        match app.keys.check_origin(client, req_origin) {
            crate::origins::OriginDecision::ServerKey => Cors::None,
            crate::origins::OriginDecision::Allowed(origin) => Cors::Echo(origin.to_owned()),
            crate::origins::OriginDecision::Denied => {
                let day_str = usage::day(arrival_day);
                ensure_usage_day(&app.usage, client.managed, &day_str).await;
                app.usage
                    .refused(client, endpoint.label, app.admission.kind(endpoint.queue), arrival_day, "origin_not_allowed");
                return crate::origins::origin_not_allowed();
            }
        }
    } else if anonymous_keyed {
        // Match /v1/health: allow browsers to read unauthenticated public metadata
        // from allowed-scheme origins without reflecting the origin, and vary on Origin.
        let wildcard = matches!(
            req_origin,
            crate::origins::RequestOrigin::Valid(origin) if crate::origins::is_allowed_origin_scheme(origin)
        );
        Cors::Public { wildcard }
    } else {
        // Open/keyless server: allow loopback (and explicitly configured bind /
        // allowed) origins with CORS echo; block cross-origin metered/POST requests
        // so remote webpages cannot trigger routing or customizer work on localhost.
        match crate::origins::request_open_origin(req.headers()) {
            crate::origins::RequestOrigin::Absent => Cors::None,
            crate::origins::RequestOrigin::Valid(origin) if crate::origins::is_allowed_open_origin(origin, &app.allowed_hosts) => Cors::Echo(origin.to_owned()),
            crate::origins::RequestOrigin::Valid(_) | crate::origins::RequestOrigin::Invalid => {
                if endpoint.metered() || req.method() != Method::GET {
                    return crate::origins::origin_not_allowed();
                }
                Cors::None
            }
        }
    };
    let grant = if anonymous_keyed {
        gates::Grant::public(app.keys.offers(Capability::DRIVING))
    } else {
        gates::Grant::of(client.as_ref())
    };
    req.extensions_mut().insert(grant);
    let mut response = run_keyed(app, endpoint, client, req, next, arrived, arrival_day).await;
    if endpoint.optional_key {
        crate::origins::add_vary(response.headers_mut(), "Authorization");
    }
    match cors {
        Cors::None => {}
        Cors::Echo(origin) => crate::origins::attach_cors(&mut response, &origin),
        Cors::Public { wildcard } => {
            if wildcard {
                response
                    .headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
            }
            crate::origins::add_vary_origin(response.headers_mut());
        }
    }
    response
}

pub(crate) fn method_not_allowed(allowed: AllowedMethod) -> Response {
    let mut response = answer(Err(Problem::new(
        405,
        "method_not_allowed",
        format!("Couldn't read that request: use {} for this request.", allowed.as_str()),
    )));
    response.headers_mut().insert(header::ALLOW, header::HeaderValue::from_static(allowed.as_str()));
    response
}

async fn run_keyed(
    app: Arc<App>,
    endpoint: Endpoint,
    client: Option<clients::Identity>,
    req: Request,
    next: Next,
    arrived: Instant,
    arrival_day: u64,
) -> Response {
    // Reject wrong HTTP methods before capability checks, metering, or body
    // reads so a wrong method never burns quota or returns a misleading Allow.
    if !endpoint.allows(req.method()) {
        return method_not_allowed(endpoint.method);
    }
    // The endpoint gate, before any metering (no rate token, quota or pool
    // slot) and before unmetered GETs leave (transit sources).
    if let Some(capability) = endpoint.capability
        && let Some(client) = &client
        && let Some(refusal) = app.keys.refuse(client, &[capability])
    {
        let day_str = usage::day(arrival_day);
        ensure_usage_day(&app.usage, client.managed, &day_str).await;
        app.usage
            .refused(client, endpoint.label, app.admission.kind(endpoint.queue), arrival_day, "not_in_plan");
        return gates::refusal(refusal);
    }
    // Unmetered GET endpoints leave here, after auth and the endpoint gate.
    if !endpoint.metered() {
        return next.run(req).await;
    }
    let Some(client) = client else {
        return admit(app, endpoint, req, next).await;
    };
    let kind = app.admission.kind(endpoint.queue);
    // On UTC midnight rollover, preload the day file off the async worker thread.
    let day_str = usage::day(arrival_day);
    ensure_usage_day(&app.usage, client.managed, &day_str).await;
    // The key's limits (month, day, concurrency, rate), then what the key
    // holds beside the server's pools (`Keys::hold`).
    let (mut ticket, lease) = app.usage.begin(&client, endpoint.label, kind, arrival_day, arrived);
    let admitted = lease.and_then(|lease| Ok((lease, app.keys.hold(&client, &endpoint, kind)?)));
    let mut pool_busy = false;
    let response = match admitted {
        Err(limit) => {
            pool_busy = limit.pool_busy;
            limit_response(limit)
        }
        Ok((lease, hold)) => {
            METERED
                .scope(
                    Metered {
                        ticket: ticket.clone(),
                        _lease: lease,
                        _hold: Arc::new(hold),
                    },
                    admit(app, endpoint, req, next),
                )
                .await
        }
    };
    // A request whose body picked a usage label is counted under it.
    if let Some(label) = response.extensions().get::<usage::Label>() {
        ticket.relabel(label.0);
    }
    ticket.answer(
        response.status().as_u16(),
        if pool_busy {
            Some("pool_busy")
        } else {
            response.extensions().get::<ProblemCode>().map(|c| c.0)
        },
    );
    response
}

pub(crate) async fn admit(app: Arc<App>, endpoint: Endpoint, req: Request, next: Next) -> Response {
    // Fail fast if the destination queue is already full, without reading the
    // body or holding a queue permit across slow uploads.
    if let Err(full) = app.admission.check_queue_available(endpoint.queue) {
        return answer(Err(full));
    }
    let upload = match app.admission.admit_upload(endpoint.queue) {
        Ok(permit) => permit,
        Err(full) => return answer(Err(full)),
    };
    let (parts, body) = req.into_parts();
    // Buffer the request body under the bounded upload semaphore BEFORE
    // acquiring the routing/family queue permit so slow-POST uploads cannot
    // exhaust routing concurrency slots.
    let upload_started = Instant::now();
    let bytes = match tokio::time::timeout_at((upload_started + app.admission.upload_wait).into(), to_bytes(body, MAX_BODY_BYTES)).await {
        Err(_) => return answer(Err(Problem::new(408, "timeout", "The request took too long to arrive."))),
        Ok(Err(e)) => {
            use std::error::Error;
            if e.source().is_some_and(|cause| cause.is::<http_body_util::LengthLimitError>()) {
                return answer(Err(Problem::new(413, "too_large", "Requests can be up to 1 MB.")));
            }
            return answer(Err(Problem::bad("Couldn't read that request: the upload stopped.")));
        }
        Ok(Ok(bytes)) => bytes,
    };
    if upload_started.elapsed() >= app.admission.upload_wait {
        return answer(Err(Problem::new(408, "timeout", "The request took too long to arrive.")));
    }
    drop(upload);
    let permit = match app.admission.admit(endpoint.queue) {
        Ok(permit) => Some(permit),
        Err(full) => return answer(Err(full)),
    };
    ADMITTED
        .scope(
            Admitted {
                queued: Instant::now(),
                permit: Mutex::new(permit),
                queue: endpoint.queue,
            },
            next.run(Request::from_parts(parts, Body::from(bytes))),
        )
        .await
}

#[cfg(test)]
mod helper_tests;
#[cfg(test)]
mod load_tests;
#[cfg(test)]
mod pin_tests;

#[cfg(test)]
mod cors_tests {
    use crate::{App, Map, router, support};
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{StatusCode, header};
    use std::sync::Arc;
    use tower::ServiceExt;

    fn open_app() -> Arc<App> {
        let n = support::Network::new(&[[0, 0], [1000, 0]]);
        Arc::new(App::of(Map::new(Box::leak(Box::new(n.build())))).with_workers(1))
    }

    #[tokio::test]
    async fn keyless_server_emits_cors_only_for_loopback_http_origins() {
        let r = router(open_app());
        for origin in ["http://localhost:8080", "http://127.0.0.1:8080", "http://[::1]:8080"] {
            let req = Request::get("/v1/coverage").header(header::ORIGIN, origin).body(Body::empty()).unwrap();
            let res = r.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
            assert!(
                res.headers()
                    .get_all(header::VARY)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .flat_map(|s| s.split(','))
                    .any(|token| token.trim().eq_ignore_ascii_case("origin")),
                "{origin}"
            );
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
        }

        for origin in ["https://evil.com", "http://192.168.1.5:8080", "http://example.com", "null"] {
            let req = Request::get("/v1/coverage").header(header::ORIGIN, origin).body(Body::empty()).unwrap();
            let res = r.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{origin}");
        }
    }

    #[tokio::test]
    async fn keyed_server_never_emits_loopback_cors_for_unauthenticated_or_server_key_requests() {
        let n = support::Network::new(&[[0, 0], [1000, 0]]);
        let keyed_app = Arc::new(
            App::of(Map::new(Box::leak(Box::new(n.build()))))
                .with_workers(1)
                .with_keys(vec!["secret".into()]),
        );
        let r = router(keyed_app);

        let unauth = Request::post("/v1/route")
            .header(header::ORIGIN, "http://localhost:8080")
            .body(Body::empty())
            .unwrap();
        let res = r.clone().oneshot(unauth).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        let invalid_key = Request::get("/v1/coverage")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .header(header::ORIGIN, "http://localhost:8080")
            .body(Body::empty())
            .unwrap();
        let res = r.clone().oneshot(invalid_key).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        let server_key = Request::get("/v1/coverage")
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::ORIGIN, "http://localhost:8080")
            .body(Body::empty())
            .unwrap();
        let res = r.oneshot(server_key).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }

    #[tokio::test]
    async fn open_server_blocks_cross_origin_posts_preflights_and_dns_rebinding_hosts() {
        use axum::body::to_bytes;
        use serde_json::Value;

        let app = Arc::new(App::new(crate::test_util::fixture_graph()).with_workers(1).with_explore());
        let r = router(app);
        let route_payload = r#"{"waypoints":[[-90.259,38.6076],[-90.25,38.6076]]}"#;

        // 1. Cross-origin OPTIONS preflight on open server is rejected for non-loopback origins.
        for bad_origin in ["https://attacker.example", "http://evil.example:8080", "http://192.168.1.5:8080", "null"] {
            let opt = Request::builder()
                .method("OPTIONS")
                .uri("/v1/route")
                .header(header::HOST, "127.0.0.1:8780")
                .header(header::ORIGIN, bad_origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap();
            let res = r.clone().oneshot(opt).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "preflight should reject {bad_origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

            // Cross-origin JSON POST on open server is also rejected before executing handler.
            let post = Request::post("/v1/route")
                .header(header::HOST, "127.0.0.1:8780")
                .header(header::ORIGIN, bad_origin)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::new(crate::test_util::UnreadBody))
                .unwrap();
            let res = r.clone().oneshot(post).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "POST should reject {bad_origin}");
            let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["code"], "origin_not_allowed");
        }

        // 2. Loopback Origins and Hosts (as used by `sidewinder demo` / `--explore`) succeed seamlessly.
        for (host, origin) in [
            ("127.0.0.1:8780", "http://127.0.0.1:8780"),
            ("localhost:8780", "http://localhost:8780"),
            ("[::1]:8780", "http://[::1]:8780"),
            ("127.0.0.1:8780", "http://localhost:5173"),
        ] {
            let page = Request::get("/").header(header::HOST, host).body(Body::empty()).unwrap();
            assert_eq!(r.clone().oneshot(page).await.unwrap().status(), StatusCode::OK, "explore {host}");

            let opt = Request::builder()
                .method("OPTIONS")
                .uri("/v1/route")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap();
            let res = r.clone().oneshot(opt).await.unwrap();
            assert_eq!(res.status(), StatusCode::NO_CONTENT, "loopback preflight {origin}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);

            let post = Request::post("/v1/route")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(route_payload))
                .unwrap();
            let res = r.clone().oneshot(post).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "loopback POST {host}/{origin}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        }

        // 3. DNS rebinding (`Host: attacker.example:8780`) is blocked on /, /v1/health, and /v1/route.
        for (method, uri) in [("GET", "/"), ("GET", "/v1/health"), ("POST", "/v1/route")] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "attacker.example:8780")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::new(crate::test_util::UnreadBody))
                .unwrap();
            let res = r.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "rebinding {method} {uri}");
            let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["code"], "host_not_allowed");
        }

        // 1b. Open-server GET /v1/health omits ACAO for remote origins (never `*`),
        //     and echoes ACAO for loopback origins.
        let health_evil = Request::get("/v1/health")
            .header(header::HOST, "127.0.0.1:8780")
            .header(header::ORIGIN, "https://attacker.example")
            .body(Body::empty())
            .unwrap();
        let res_he = r.clone().oneshot(health_evil).await.unwrap();
        assert_eq!(res_he.status(), StatusCode::OK);
        assert!(
            res_he.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "open /v1/health must not emit ACAO for foreign origins"
        );
        for ok_origin in ["http://localhost:8780", "https://localhost:5173"] {
            let health_ok = Request::get("/v1/health")
                .header(header::HOST, "127.0.0.1:8780")
                .header(header::ORIGIN, ok_origin)
                .body(Body::empty())
                .unwrap();
            let res_ho = r.clone().oneshot(health_ok).await.unwrap();
            assert_eq!(res_ho.status(), StatusCode::OK);
            assert_eq!(res_ho.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ok_origin);
        }

        // 4. Explicit non-wildcard `--host` (IPv4 and IPv6) and `--allow-host`
        //    (Docker service names / reverse-proxy hostnames) work end-to-end,
        //    while unlisted hosts remain blocked.
        let lan_app = Arc::new(
            App::new(crate::test_util::fixture_graph())
                .with_workers(1)
                .with_bind_host("192.168.1.20")
                .with_bind_host("fd00::1")
                .with_allowed_hosts(["sidewinder", "routing.example.com"]),
        );
        let lan_r = router(lan_app);
        for (host, origin) in [
            ("192.168.1.20:8780", "http://192.168.1.20:8780"),
            ("[fd00::1]:8780", "http://[fd00::1]:8780"),
            ("sidewinder:8780", "http://sidewinder:8780"),
            ("routing.example.com", "https://routing.example.com"),
        ] {
            let opt = Request::builder()
                .method("OPTIONS")
                .uri("/v1/route")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap();
            let opt_res = lan_r.clone().oneshot(opt).await.unwrap();
            assert_eq!(opt_res.status(), StatusCode::NO_CONTENT, "preflight {host}/{origin}");
            assert_eq!(opt_res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);

            let health = Request::get("/v1/health")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .unwrap();
            let health_res = lan_r.clone().oneshot(health).await.unwrap();
            assert_eq!(health_res.status(), StatusCode::OK, "health {host}/{origin}");
            assert_eq!(health_res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);

            let post = Request::post("/v1/route")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(route_payload))
                .unwrap();
            let post_res = lan_r.clone().oneshot(post).await.unwrap();
            assert_eq!(post_res.status(), StatusCode::OK, "POST {host}/{origin}");
            assert_eq!(post_res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        }
        let lan_bad = Request::get("/v1/health")
            .header(header::HOST, "attacker.example:8780")
            .body(Body::empty())
            .unwrap();
        assert_eq!(lan_r.oneshot(lan_bad).await.unwrap().status(), StatusCode::FORBIDDEN);

        // 5. Keyed server allows arbitrary public `Host` headers (behind reverse proxy).
        let keyed_app = Arc::new(App::new(crate::test_util::fixture_graph()).with_workers(1).with_keys(vec!["secret".into()]));
        let keyed_r = router(keyed_app);
        let public_host = Request::get("/v1/health").header(header::HOST, "api.example.com").body(Body::empty()).unwrap();
        assert_eq!(keyed_r.oneshot(public_host).await.unwrap().status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod batch_quota_tests {
    use crate::admission::{Endpoint, Keys, Presented, QueueKind, Who};
    use crate::clients::{Identity, OverMonthly, Plan};
    use crate::family::{self, Family, Mount};
    use crate::{App, Map, Problem, router, support, usage};
    use axum::Json;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{StatusCode, header};
    use axum::response::Response;
    use axum::routing::post;
    use serde_json::{Value, json};
    use sidewinder_core::search::SearchControl;
    use std::sync::Arc;
    use tokio::sync::{Notify, oneshot};
    use tower::ServiceExt;

    struct ClockGuard;
    impl ClockGuard {
        fn set(unix: u64) -> Self {
            usage::CLOCK.with(|c| c.set(Some(unix)));
            Self
        }
    }
    impl Drop for ClockGuard {
        fn drop(&mut self) {
            usage::CLOCK.with(|c| c.set(None));
        }
    }

    struct SingleKey {
        bearer: String,
        identity: Identity,
    }
    impl Keys for SingleKey {
        fn identify(&self, key: &Presented) -> Who {
            if key.key == self.bearer {
                Who::Key(self.identity.clone())
            } else {
                Who::Unknown
            }
        }
        fn open(&self) -> bool {
            false
        }
    }

    struct Pause {
        entered: std::sync::Mutex<Option<oneshot::Sender<()>>>,
        release: Notify,
    }

    struct BatchFamily {
        paused: Option<Arc<Pause>>,
    }
    impl BatchFamily {
        fn simple() -> Arc<Self> {
            Arc::new(Self { paused: None })
        }
        fn with_pause() -> (Arc<Self>, oneshot::Receiver<()>) {
            let (tx, rx) = oneshot::channel();
            (
                Arc::new(Self {
                    paused: Some(Arc::new(Pause {
                        entered: std::sync::Mutex::new(Some(tx)),
                        release: Notify::new(),
                    })),
                }),
                rx,
            )
        }
    }
    impl Family for BatchFamily {
        fn mount(self: Arc<Self>, m: &mut Mount) {
            m.queue("batch", 8, QueueKind::Search, || Problem::new(503, "busy", "Batch queue is busy right now."));
            let paused = self.paused.clone();
            m.route(
                Endpoint::new("/v1/test/batch", "batch"),
                post(move |body: Result<Json<Value>, _>| {
                    let paused = paused.clone();
                    async move { batch_handler(body, paused).await }
                }),
            );
        }
    }

    async fn batch_handler(body: Result<Json<Value>, axum::extract::rejection::JsonRejection>, paused: Option<Arc<Pause>>) -> Response {
        let body = match family::json_body(body) {
            Ok(v) => v,
            Err(resp) => return *resp,
        };
        let count = body["count"].as_u64().unwrap_or(1);
        let extra = count.saturating_sub(1);
        let quota = match family::charge_extra_quota(extra) {
            Ok(guard) => guard,
            Err(resp) => return *resp,
        };
        if body["busy"].as_bool() == Some(true) {
            return family::answer(Err(Problem::new(503, "busy", "Batch backend busy.")));
        }
        if body["pause"].as_bool() == Some(true)
            && let Some(p) = paused
        {
            if let Some(tx) = p.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            p.release.notified().await;
        }
        quota.commit();
        family::answer(Ok(json!({ "count": count })))
    }

    fn test_app(dir: &crate::test_util::Temp, plan: Plan, family: Arc<BatchFamily>) -> Arc<App> {
        let n = support::Network::new(&[[0, 0], [1000, 0]]);
        let keys = Arc::new(SingleKey {
            bearer: "batch-test-key".into(),
            identity: Identity::new("batch_client", plan),
        });
        Arc::new(
            App::of(Map::new(Box::leak(Box::new(n.build()))))
                .with_workers(1)
                .with_usage_dir(Some(dir.0.clone()))
                .unwrap()
                .with_key_source(keys)
                .mount(family),
        )
    }

    async fn post_batch(r: &axum::Router, bearer: Option<&str>, body: Value) -> (StatusCode, header::HeaderMap, Value) {
        let mut req = Request::post("/v1/test/batch").header(header::CONTENT_TYPE, "application/json");
        if let Some(key) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let res = r.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, headers, json)
    }

    #[tokio::test]
    async fn batch_family_endpoint_charges_50_units_on_burst_10_plan() {
        let unix = 1_794_787_200 + 600; // 2026-11-16 00:10:00 UTC
        let _clock = ClockGuard::set(unix);
        let dir = crate::test_util::Temp::new();
        let plan = Plan {
            requests_per_second: Some(10),
            burst: Some(10),
            daily_requests: Some(100),
            monthly_requests: Some(1000),
            over_monthly: Some(OverMonthly::Refuse),
            concurrent: Some(4),
            internal: false,
            driving: false,
        };
        let app = test_app(&dir, plan, BatchFamily::simple());
        let r = router(app.clone());

        let (status, _, body) = post_batch(&r, Some("batch-test-key"), json!({"count": 50})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 50);

        app.usage.flush().unwrap();
        let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
        let c = &daily.clients["batch_client"]["/v1/test/batch"];
        assert_eq!(c.admitted, 50);
        assert_eq!(c.requests, 50);
        assert_eq!(c.answers.get("200"), Some(&1));
        assert!(c.rejections.is_empty());

        // 9 more single requests immediately succeed, proving only 1 burst token was spent.
        for _ in 0..9 {
            let (status, _, _) = post_batch(&r, Some("batch-test-key"), json!({"count": 1})).await;
            assert_eq!(status, StatusCode::OK);
        }
        app.usage.flush().unwrap();
        let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
        let c = &daily.clients["batch_client"]["/v1/test/batch"];
        assert_eq!(c.admitted, 59);
        assert_eq!(c.requests, 59);
        assert_eq!(c.answers.get("200"), Some(&10));
    }

    #[tokio::test]
    async fn batch_family_endpoint_refuses_atomically_on_daily_and_monthly_caps() {
        let unix = 1_794_787_200 + 3600; // 2026-11-16 01:00:00 UTC
        let _clock = ClockGuard::set(unix);

        // Daily cap refusal
        {
            let dir = crate::test_util::Temp::new();
            let plan = Plan {
                requests_per_second: Some(10),
                burst: Some(10),
                daily_requests: Some(60),
                monthly_requests: Some(1000),
                over_monthly: Some(OverMonthly::Refuse),
                concurrent: Some(4),
                internal: false,
                driving: false,
            };
            let app = test_app(&dir, plan, BatchFamily::simple());
            let r = router(app.clone());

            let (status, _, _) = post_batch(&r, Some("batch-test-key"), json!({"count": 20})).await;
            assert_eq!(status, StatusCode::OK);

            let (status, headers, body) = post_batch(&r, Some("batch-test-key"), json!({"count": 50})).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["code"], "rate_limited");
            assert_eq!(
                headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
                Some((86400 - unix % 86400).to_string().as_str())
            );

            app.usage.flush().unwrap();
            let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
            let c = &daily.clients["batch_client"]["/v1/test/batch"];
            assert_eq!(c.admitted, 20);
            assert_eq!(c.requests, 21);
            assert_eq!(c.answers.get("200"), Some(&1));
            assert_eq!(c.answers.get("4xx:rate_limited"), Some(&1));
            assert_eq!(c.rejections.get("rate_limited"), Some(&1));
            assert!(!c.rejections.contains_key("pool_busy"));
        }

        // Monthly cap refusal
        {
            let dir = crate::test_util::Temp::new();
            let plan = Plan {
                requests_per_second: Some(10),
                burst: Some(10),
                daily_requests: Some(100),
                monthly_requests: Some(60),
                over_monthly: Some(OverMonthly::Refuse),
                concurrent: Some(4),
                internal: false,
                driving: false,
            };
            let app = test_app(&dir, plan, BatchFamily::simple());
            let r = router(app.clone());

            let (status, _, _) = post_batch(&r, Some("batch-test-key"), json!({"count": 20})).await;
            assert_eq!(status, StatusCode::OK);

            let (status, headers, body) = post_batch(&r, Some("batch-test-key"), json!({"count": 50})).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["code"], "monthly_limit");
            assert_eq!(
                headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
                Some(usage::to_next_month(unix).to_string().as_str())
            );

            app.usage.flush().unwrap();
            let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
            let c = &daily.clients["batch_client"]["/v1/test/batch"];
            assert_eq!(c.admitted, 20);
            assert_eq!(c.requests, 21);
            assert_eq!(c.answers.get("200"), Some(&1));
            assert_eq!(c.answers.get("4xx:monthly_limit"), Some(&1));
            assert_eq!(c.rejections.get("monthly_limit"), Some(&1));
            assert!(!c.rejections.contains_key("pool_busy"));
        }
    }

    #[tokio::test]
    async fn batch_family_endpoint_refunds_extra_on_busy_and_disconnect() {
        let unix = 1_794_787_200 + 7200;
        let _clock = ClockGuard::set(unix);
        let dir = crate::test_util::Temp::new();
        let plan = Plan {
            requests_per_second: Some(10),
            burst: Some(10),
            daily_requests: Some(100),
            monthly_requests: Some(1000),
            over_monthly: Some(OverMonthly::Refuse),
            concurrent: Some(4),
            internal: false,
            driving: false,
        };
        let (family, paused_rx) = BatchFamily::with_pause();
        let app = test_app(&dir, plan, family);
        let r = router(app.clone());

        // 503 busy without commit refunds both the 49 extra and Ticket 0's 1 admitted.
        let (status, _, body) = post_batch(&r, Some("batch-test-key"), json!({"count": 50, "busy": true})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "busy");
        app.usage.flush().unwrap();
        let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
        let c = &daily.clients["batch_client"]["/v1/test/batch"];
        assert_eq!(c.admitted, 0);
        assert_eq!(c.requests, 1);
        assert_eq!(c.answers.get("5xx"), Some(&1));
        assert_eq!(c.rejections.get("busy"), Some(&1));

        // Client disconnect (dropped future) refunds the 49 extra via Drop.
        let r_clone = r.clone();
        let task = tokio::spawn(async move {
            let _ = post_batch(&r_clone, Some("batch-test-key"), json!({"count": 50, "pause": true})).await;
        });
        paused_rx.await.unwrap();
        task.abort();
        let _ = task.await;

        app.usage.flush().unwrap();
        let daily = usage::Daily::read(&dir.0, &usage::day(unix)).unwrap();
        let c = &daily.clients["batch_client"]["/v1/test/batch"];
        assert_eq!(c.admitted, 1, "only Ticket 0's initial admission remains; 49 extra refunded");
        assert_eq!(c.requests, 2, "1 prior busy request + 1 disconnected HTTP request; 49 extra refunded");
    }

    #[tokio::test]
    async fn charge_extra_quota_is_noop_outside_metered_and_on_open_server() {
        let guard = family::charge_extra_quota(49).expect("outside METERED returns no-op");
        guard.commit();
        let guard2 = family::charge_extra_quota(49).expect("outside METERED drop is no-op");
        drop(guard2);

        let n = support::Network::new(&[[0, 0], [1000, 0]]);
        let open_app = Arc::new(App::of(Map::new(Box::leak(Box::new(n.build())))).with_workers(1).mount(BatchFamily::simple()));
        let r = router(open_app);
        let (status, _, body) = post_batch(&r, None, json!({"count": 50})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 50);
    }

    #[test]
    fn family_route_respects_precancelled_search_control() {
        let app = crate::test_util::fixture_app();
        let body: family::RouteBody = crate::street::read(json!({
            "waypoints": [[-90.259, 38.6076], [-90.254, 38.6076]],
            "mode": "bike"
        }))
        .unwrap();

        let ok = family::route(&app, &body, &SearchControl::request()).expect("uncancelled route succeeds");
        assert!(ok["distance"].as_u64().unwrap() > 0);

        let cancelled = SearchControl::request();
        cancelled.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let err = family::route(&app, &body, &cancelled).expect_err("pre-cancelled control must cancel");
        assert_eq!(err.status, 408);
        assert_eq!(err.code, "cancelled");
    }
}
