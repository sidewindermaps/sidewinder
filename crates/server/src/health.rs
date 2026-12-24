//! Health's immutable JSON, and page-residency sampling away from requests.

use crate::admission::{ensure_usage_day, identity};
use crate::{App, Map, Problem, answer, profiles, share};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often `resident` is sampled. It's for monitoring, and a sample walks
/// every pinned search section (about 30 GiB live; 0.4 s on a Mac for that
/// much), so not more often than a monitor could use it.
pub(crate) const REFRESH_EVERY: Duration = Duration::from_secs(30);

/// All JSON except the resident numbers. Each map fragment ends just before
/// its resident value, so refreshes copy bytes rather than serialize rows.
struct Template {
    prefix: Vec<u8>,
    maps: Vec<Vec<u8>>,
    capacity: usize,
}

impl Template {
    fn new(header: &Value, maps: &[Value]) -> Self {
        let mut prefix = serde_json::to_vec(header).expect("health header");
        prefix.pop(); // The header's closing object brace.
        prefix.extend_from_slice(b",\"maps\":[");
        let maps: Vec<_> = maps
            .iter()
            .enumerate()
            .map(|(i, map)| {
                let mut bytes = Vec::new();
                if i > 0 {
                    bytes.push(b',');
                }
                serde_json::to_writer(&mut bytes, map).expect("health map");
                bytes.pop(); // The map's closing object brace.
                bytes.extend_from_slice(b",\"resident\":");
                bytes
            })
            .collect();
        let capacity = prefix.len() + maps.iter().map(|m| m.len() + 8).sum::<usize>() + 2;
        Self { prefix, maps, capacity }
    }

    fn render(&self, resident: &[Option<f64>]) -> Bytes {
        let mut bytes = Vec::with_capacity(self.capacity);
        bytes.extend_from_slice(&self.prefix);
        for (map, value) in self.maps.iter().zip(resident) {
            bytes.extend_from_slice(map);
            serde_json::to_writer(&mut bytes, value).expect("resident number");
            bytes.push(b'}');
        }
        bytes.extend_from_slice(b"]}");
        bytes.into()
    }
}

struct Snapshot {
    resident: Vec<Option<f64>>,
    /// Full coverage first, then the monitor answer without rows.
    bodies: [Bytes; 2],
}

pub(super) struct Health {
    templates: [Template; 2],
    /// The public answer by whether developer keys drive, then by coverage.
    public: [[Bytes; 2]; 2],
    sections: Vec<Vec<&'static [u8]>>,
    /// Readers only clone a Bytes handle. Sampling, rendering and freeing
    /// the previous buffers all happen outside this lock.
    snapshot: RwLock<Snapshot>,
}

impl Health {
    pub(super) fn new(maps: &[Map], transit: bool) -> Self {
        // The car's profiles are listed on a server that drives: always in
        // internal health, and in public health while some tier offers
        // driving to developer keys (`public_body`).
        let driving = maps.iter().any(|m| !m.g.car_ways.is_empty());
        let header = json!({
            "ok": true,
            "engine": "sidewinder",
            "version": env!("CARGO_PKG_VERSION"),
            "source": "https://github.com/sidewindermaps/sidewinder",
            "modes": super::profiles::modes(driving),
        });
        let mut public_transit = Vec::with_capacity(maps.len());
        let entries = maps
            .iter()
            .map(|m| {
                let meta = m.g.meta();
                let mut value = json!({
                    "region": m.region,
                    "builtAt": m.built_at,
                    "osmAsOf": m.osm_as_of,
                    "coverage": m.coverage.to_json(),
                    // The map's own facts: internal health only.
                    "source": meta["source"],
                    "elevation": meta["elevation"],
                    "junctions": m.g.n_nodes(),
                    "stretches": m.g.n_edges(),
                });
                if m.g.car_roads {
                    value["carRoads"] = json!(true);
                }
                if !m.g.car_ways.is_empty() {
                    value["driving"] = json!(true);
                }
                // Which estimate long trips search under: the hierarchy's, or
                // landmarks'. Internal health only.
                value["estimate"] = json!(m.estimate());
                // Transit: only served with --transit, so only then here.
                if let Some(t) = &m.transit
                    && transit
                {
                    value["transit"] = t.health();
                    public_transit.push(t.health_for(crate::clients::Access::Public));
                } else {
                    public_transit.push(None);
                }
                value
            })
            .collect();
        Self::from_static_with_public_transit(header, entries, Some(public_transit), maps.iter().map(|m| m.pinned_set.clone()).collect())
    }

    #[cfg(test)]
    fn from_static(header: Value, maps: Vec<Value>, sections: Vec<Vec<&'static [u8]>>) -> Self {
        Self::from_static_with_public_transit(header, maps, None, sections)
    }

    fn from_static_with_public_transit(
        header: Value,
        mut maps: Vec<Value>,
        public_transit: Option<Vec<Option<Value>>>,
        sections: Vec<Vec<&'static [u8]>>,
    ) -> Self {
        let full = Template::new(&header, &maps);
        for map in &mut maps {
            map["coverage"].as_object_mut().unwrap().remove("rows");
            if let Some(coverage) = map.get_mut("transit").and_then(|t| t.get_mut("coverage")).and_then(Value::as_object_mut) {
                coverage.remove("rows");
            }
        }
        let templates = [full, Template::new(&header, &maps)];
        let public = [false, true].map(|offered| {
            [0usize, 1usize].map(|compact| {
                let mut value: Value = serde_json::from_slice(&templates[compact].render(&vec![None; maps.len()])).expect("health JSON");
                // Car is listed only where the server drives and developer
                // keys may: while no tier offers driving, it's internal only.
                if !offered && value.get("modes").is_some() {
                    value["modes"] = super::profiles::modes(false);
                }
                for (i, map) in value["maps"].as_array_mut().unwrap().iter_mut().enumerate() {
                    let obj = map.as_object_mut().unwrap();
                    for field in ["resident", "driving", "estimate", "source", "elevation", "junctions", "stretches"] {
                        obj.remove(field);
                    }
                    if let Some(pub_tr) = &public_transit {
                        match &pub_tr[i] {
                            Some(tr) => {
                                let mut tr = tr.clone();
                                if compact == 1
                                    && let Some(cov) = tr.get_mut("coverage").and_then(Value::as_object_mut)
                                {
                                    cov.remove("rows");
                                }
                                obj.insert("transit".into(), tr);
                            }
                            None => {
                                obj.remove("transit");
                            }
                        }
                    }
                }
                Bytes::from(serde_json::to_vec(&value).expect("public health"))
            })
        });
        let resident = Self::sample(&sections, sidewinder_core::sections::resident);
        let bodies = templates.each_ref().map(|t| t.render(&resident));
        Self {
            templates,
            public,
            sections,
            snapshot: RwLock::new(Snapshot { resident, bodies }),
        }
    }

    fn sample(sections: &[Vec<&'static [u8]>], mut measure: impl FnMut(&[&[u8]]) -> f64) -> Vec<Option<f64>> {
        sections
            .iter()
            .map(|s| (!s.is_empty()).then(|| (measure(s) * 1000.0).floor() / 1000.0))
            .collect()
    }

    fn refresh(&self, measure: impl FnMut(&[&[u8]]) -> f64) {
        let resident = Self::sample(&self.sections, measure);
        if self.snapshot.read().unwrap_or_else(PoisonError::into_inner).resident == resident {
            return;
        }
        let bodies = self.templates.each_ref().map(|t| t.render(&resident));
        let next = Snapshot { resident, bodies };
        let previous = std::mem::replace(&mut *self.snapshot.write().unwrap_or_else(PoisonError::into_inner), next);
        drop(previous);
    }

    /// `drives`: whether unauthenticated or public callers may drive.
    pub(super) fn public_body(&self, coverage: bool, drives: bool) -> Bytes {
        self.public[usize::from(drives)][usize::from(!coverage)].clone()
    }

    /// The internal answer, the cached buffer itself.
    pub(super) fn body(&self, coverage: bool) -> Bytes {
        self.snapshot.read().unwrap_or_else(PoisonError::into_inner).bodies[usize::from(!coverage)].clone()
    }
}

/// Where a block goes in health's answer. Blocks follow the maps in this
/// order, whatever order they're pushed in; within a place, in the order pushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// Right after the maps: key-store status (`clientStore`).
    AfterMaps,
    /// Mounted endpoint families, in mount order.
    Extensions,
    /// Bike share's systems (`share`).
    Share,
    /// The customizer's caches (`customizer`), internal only.
    Customizer,
    /// Each map's long-trip pool (`hierarchy`), internal only.
    Hierarchy,
    /// Last: trailing extension blocks.
    Last,
}

impl Place {
    const COUNT: usize = Place::Last as usize + 1;
}

/// Health's blocks from what isn't the maps: each a name and its JSON
/// value's bytes, at its place. Only what was last published: making one
/// never opens or waits on anything.
#[derive(Default)]
pub struct Blocks {
    at: [Vec<(&'static str, Vec<u8>)>; Place::COUNT],
}

impl Blocks {
    pub fn push(&mut self, place: Place, name: &'static str, value: Vec<u8>) {
        self.at[place as usize].push((name, value));
    }

    /// `body` (the maps' answer) with every block added at its end, place
    /// by place. With none, the same buffer: an unconfigured server keeps
    /// its cached bytes.
    pub(crate) fn render(&self, body: Bytes) -> Bytes {
        if self.at.iter().all(Vec::is_empty) || body.last() != Some(&b'}') {
            return body;
        }
        let mut bytes = body[..body.len() - 1].to_vec();
        for (name, value) in self.at.iter().flatten() {
            bytes.extend_from_slice(b",\"");
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(b"\":");
            bytes.extend_from_slice(value);
        }
        bytes.push(b'}');
        bytes.into()
    }
}

/// Owned by serve, not App: no ownership cycle, and no sampler left behind
/// when a server shuts down or its future is dropped. The mapped sections
/// themselves already have process lifetime.
pub(super) struct Refresher {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Refresher {
    pub(super) fn start(health: Arc<Health>) -> std::io::Result<Self> {
        Self::with_measure(health, REFRESH_EVERY, sidewinder_core::sections::resident)
    }

    fn with_measure(health: Arc<Health>, every: Duration, mut measure: impl FnMut(&[&[u8]]) -> f64 + Send + 'static) -> std::io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new().name("health-resident".into()).spawn(move || {
            let mut next = Instant::now() + every;
            while let Err(mpsc::RecvTimeoutError::Timeout) = receiver.recv_timeout(next.saturating_duration_since(Instant::now())) {
                health.refresh(&mut measure);
                next += every;
                // Keep the cadence without queuing missed samples
                // if an unusually slow probe lasts longer than one period.
                let now = Instant::now();
                if next < now {
                    next = now + every;
                }
            }
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Refresher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl App {
    /// Every block but the maps', each at its place: the keys', mounted
    /// families' and share's, and internally the customizer's and hierarchy's.
    pub(crate) fn health_blocks(&self, internal: bool) -> Blocks {
        let mut blocks = Blocks::default();
        self.keys.health(internal, &mut blocks);
        for f in &self.families {
            f.family.health(internal, &mut blocks);
        }
        share::health(self, internal, &mut blocks);
        if internal {
            // Each region's cache, only while a customizer is on.
            if self.customizer.is_some() {
                let regions: serde_json::Map<String, Value> = self
                    .maps
                    .iter()
                    .filter_map(|m| m.cache.as_ref().map(|c| (m.region.clone(), c.health())))
                    .collect();
                blocks.push(Place::Customizer, "customizer", serde_json::to_vec(&regions).expect("customizer health"));
            }
            // Each map's long-trip pool, an operator's view (`profiles::hierarchy`).
            blocks.push(
                Place::Hierarchy,
                "hierarchy",
                serde_json::to_vec(&profiles::hierarchy(self)).expect("hierarchy"),
            );
            // Runtime page-fault and turn-table CCH counters (internal only).
            blocks.push(Place::Last, "telemetry", self.telemetry.to_json_bytes());
        }
        blocks
    }

    pub(crate) fn internal_health(&self, coverage: bool) -> axum::body::Bytes {
        self.health_blocks(true).render(self.health_cache().body(coverage))
    }

    /// GET /v1/health, as an internal key gets it.
    pub fn health(&self) -> Value {
        // Programmatic callers keep the Value API. HTTP serves the bytes
        // directly, without parsing or copying the coverage.
        serde_json::from_slice(&self.internal_health(true)).expect("serialized health")
    }

    pub(crate) fn health_cache(&self) -> &Arc<Health> {
        self.health.get_or_init(|| Arc::new(Health::new(&self.maps, self.transit)))
    }
}

pub(crate) async fn health_handler(State(app): State<Arc<App>>, headers: HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    if headers.get_all(header::AUTHORIZATION).iter().count() > 1 {
        let unix = crate::usage::now();
        let day_str = crate::usage::day(unix);
        ensure_usage_day(&app.usage, false, &day_str).await;
        app.usage.unauthenticated_at(unix);
        return answer(Err(Problem::new(401, "unauthorized", "That needs a key.")));
    }
    let req_origin = crate::origins::request_origin(&headers);
    let client = identity(&app, &headers);
    let (internal, cors_origin, varies_on_origin) = match &client {
        Some(who) => match app.keys.check_origin(who, req_origin) {
            crate::origins::OriginDecision::Allowed(origin) => (who.plan.internal, Some(origin.to_owned()), true),
            crate::origins::OriginDecision::ServerKey => (who.plan.internal, None, false),
            crate::origins::OriginDecision::Denied => (false, None, true),
        },
        None => (false, None, !headers.contains_key(header::AUTHORIZATION)),
    };
    // Public and keyless probes stay compact by default (`?coverage=1` / `?coverage=true` opts in);
    // authenticated internal callers include coverage rows by default (`?coverage=0` / `?coverage=false` omits them).
    let coverage = if internal {
        !matches!(query.get("coverage").map(String::as_str), Some("0" | "false"))
    } else {
        matches!(query.get("coverage").map(String::as_str), Some("1" | "true"))
    };
    let health = app.health.get().expect("health prepared by router");
    let bytes = if internal {
        app.internal_health(coverage)
    } else {
        // Car is listed on keyless servers and when a configured plan offers driving.
        let drives = app.keys.open() || app.keys.offers(crate::gates::Capability::DRIVING);
        app.health_blocks(false).render(health.public_body(coverage, drives))
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "private, no-cache"),
            (header::VARY, "Authorization"),
        ],
        bytes,
    )
        .into_response();
    if let Some(origin) = &cors_origin {
        crate::origins::attach_cors(&mut response, origin);
    } else if app.keys.open() {
        // On open/keyless servers, only loopback (and explicitly configured
        // bind/allowed) origins may read /v1/health cross-origin, matching
        // OPTIONS /v1/health and GET /v1/coverage.
        if let crate::origins::RequestOrigin::Valid(origin) = crate::origins::request_open_origin(&headers)
            && crate::origins::is_allowed_open_origin(origin, &app.allowed_hosts)
        {
            crate::origins::attach_cors(&mut response, origin);
        } else if varies_on_origin {
            crate::origins::add_vary_origin(response.headers_mut());
        }
    } else {
        if !headers.contains_key(header::AUTHORIZATION)
            && let crate::origins::RequestOrigin::Valid(origin) = req_origin
            && crate::origins::is_allowed_origin_scheme(origin)
        {
            // Public unauthenticated /v1/health on keyed servers is readable from browsers too.
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header::HeaderValue::from_static("*"));
        }
        if varies_on_origin {
            crate::origins::add_vary_origin(response.headers_mut());
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SECTION: [u8; 8192] = [17; 8192];

    fn health(sections: Vec<&'static [u8]>) -> Arc<Health> {
        let coverage = json!({"bbox": [0, 0, 1, 1], "cell": 0.1, "rows": [[0, 0, 1], [1, 2, 3]]});
        Arc::new(Health::from_static(json!({"ok": true}), vec![json!({"coverage": coverage})], vec![sections]))
    }

    fn resident(health: &Health, coverage: bool) -> Value {
        serde_json::from_slice::<Value>(&health.body(coverage)).unwrap()["maps"][0]["resident"].clone()
    }

    #[test]
    fn compact_health_omits_transit_coverage_rows() {
        let coverage = json!({"rows": [[1, 2, 3]], "cell": 0.1});
        let health = Health::from_static(
            json!({"ok": true}),
            vec![json!({"coverage": coverage, "transit": {"coverage": coverage}})],
            vec![Vec::new()],
        );
        for public in [false, true] {
            for full in [false, true] {
                let body = if public { health.public_body(full, false) } else { health.body(full) };
                let value: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(value["maps"][0]["transit"]["coverage"]["rows"].is_array(), full);
            }
        }
    }

    #[test]
    fn no_store_keeps_original_bytes_and_status_is_added_only_on_request() {
        let health = health(Vec::new());
        for (coverage, expected) in [
            (
                true,
                r#"{"ok":true,"maps":[{"coverage":{"bbox":[0,0,1,1],"cell":0.1,"rows":[[0,0,1],[1,2,3]]},"resident":null}]}"#,
            ),
            (false, r#"{"ok":true,"maps":[{"coverage":{"bbox":[0,0,1,1],"cell":0.1},"resident":null}]}"#),
        ] {
            let original = Blocks::default().render(health.body(coverage));
            assert_eq!(original.as_ref(), expected.as_bytes());
            for status in ["current", "last-good"] {
                let mut blocks = Blocks::default();
                blocks.push(Place::AfterMaps, "clientStore", serde_json::to_vec(status).unwrap());
                let body = blocks.render(health.body(coverage));
                let mut wanted: Value = serde_json::from_str(expected).unwrap();
                wanted["clientStore"] = json!(status);
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), wanted);
            }
            assert_eq!(original.as_ptr(), health.body(coverage).as_ptr());
            assert!(
                !serde_json::from_slice::<Value>(&health.public_body(coverage, false))
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .contains_key("clientStore")
            );
        }
    }

    #[test]
    fn initial_sample_matches_mincore_and_bodies_share_their_storage() {
        let health = health(vec![&SECTION]);
        let expected = (sidewinder_core::sections::resident(&[&SECTION]) * 1000.0).floor() / 1000.0;
        assert_eq!(resident(&health, true), expected, "the first answer already has a real sample");
        health.refresh(sidewinder_core::sections::resident);
        for coverage in [true, false] {
            assert_eq!(resident(&health, coverage), expected);
            let first = health.body(coverage);
            let next = health.body(coverage);
            assert_eq!(first.as_ptr(), next.as_ptr(), "requests share the serialized bytes");
        }
    }

    #[test]
    fn absent_sections_stay_null_and_unchanged_samples_keep_the_buffers() {
        let health = health(Vec::new());
        let first = health.body(true);
        health.refresh(|_| panic!("no mincore for a map without sections"));
        assert!(resident(&health, true).is_null());
        assert_eq!(first.as_ptr(), health.body(true).as_ptr());
    }

    #[test]
    fn refresher_publishes_rounded_values_and_stops() {
        let health = health(vec![&SECTION]);
        let old = health.body(true);
        let calls = Arc::new(AtomicUsize::new(0));
        let measured = calls.clone();
        // Page eviction is OS-dependent. Inject the probe to deterministically
        // exercise the actual worker, rounding, publication and shutdown.
        let worker = Refresher::with_measure(health.clone(), Duration::from_millis(5), move |sections| {
            assert_eq!(sections, [SECTION.as_slice()]);
            measured.fetch_add(1, Ordering::Relaxed);
            0.7899
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while resident(&health, true) != json!(0.789) {
            assert!(Instant::now() < deadline, "the background sample is published");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(resident(&health, false), 0.789);
        assert_ne!(old.as_ptr(), health.body(true).as_ptr());
        assert!(serde_json::from_slice::<Value>(&old).is_ok(), "an in-flight answer keeps its bytes");
        drop(worker);
        assert!(calls.load(Ordering::Relaxed) > 0);
        assert_eq!(Arc::strong_count(&calls), 1, "shutdown joins the sampler and releases its probe");
        let current = health.body(true);
        health.refresh(|_| 0.78999);
        assert_eq!(current.as_ptr(), health.body(true).as_ptr(), "the same thousandths need no new body");
    }

    #[test]
    fn a_slow_probe_does_not_lock_out_readers() {
        let health = health(vec![&SECTION]);
        let sampling = health.clone();
        let reading = health.clone();
        let (started, started_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            sampling.refresh(|_| {
                started.send(()).unwrap();
                release_rx.recv().unwrap();
                0.4569
            });
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (read, read_rx) = mpsc::channel();
        let reader = thread::spawn(move || read.send(reading.body(true)).unwrap());
        let response = read_rx.recv_timeout(Duration::from_secs(2));
        // Release and join before asserting, even if a reader was blocked.
        release.send(()).unwrap();
        worker.join().unwrap();
        reader.join().unwrap();
        assert!(response.is_ok(), "a request can read the previous answer during mincore");
        assert_eq!(resident(&health, true), 0.456);
    }

    #[tokio::test]
    async fn health_sets_private_cache_control_and_vary_authorization_with_cors_merge() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let t = crate::test_util::Temp::new();
        let mut store = crate::clients::Store::defaults();
        store.add("internal".into(), "Internal".into(), "internal".into()).unwrap();
        store.add_hash("internal", crate::clients::hash("int-key")).unwrap();
        store.add("web".into(), "Web".into(), "standard".into()).unwrap();
        store
            .add_hash_with_origins("web", crate::clients::hash("web-key"), vec!["https://app.example.com".into()])
            .unwrap();
        store.write(&t.store()).unwrap();

        let app = Arc::new(App::new(crate::test_util::fixture_graph()).with_clients(t.store()).unwrap());
        let r = crate::router(app);

        let vary_tokens = |res: &Response| -> Vec<String> {
            res.headers()
                .get_all(header::VARY)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|s| s.split(','))
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        };

        for (req, expect_origin_vary) in [
            (Request::get("/v1/health").body(Body::empty()).unwrap(), true),
            (
                Request::get("/v1/health")
                    .header(header::AUTHORIZATION, "Bearer int-key")
                    .body(Body::empty())
                    .unwrap(),
                false,
            ),
        ] {
            let res = r.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers()[header::CACHE_CONTROL], "private, no-cache");
            assert_eq!(res.headers()[header::VARY], "Authorization");
            let tokens = vary_tokens(&res);
            assert!(tokens.contains(&"authorization".to_string()), "{tokens:?}");
            assert_eq!(tokens.contains(&"origin".to_string()), expect_origin_vary, "{tokens:?}");
        }

        let res_unauth_ok = r
            .clone()
            .oneshot(
                Request::get("/v1/health")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_unauth_ok.status(), StatusCode::OK);
        assert_eq!(res_unauth_ok.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let tokens = vary_tokens(&res_unauth_ok);
        assert!(tokens.contains(&"authorization".to_string()), "{tokens:?}");
        assert!(tokens.contains(&"origin".to_string()), "{tokens:?}");

        for bad_origin in ["ftp://example.com", "javascript://alert(1)", "capacitor://evil.example"] {
            let res_bad_scheme = r
                .clone()
                .oneshot(Request::get("/v1/health").header(header::ORIGIN, bad_origin).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res_bad_scheme.status(), StatusCode::OK);
            assert!(res_bad_scheme.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{bad_origin}");
            let tokens = vary_tokens(&res_bad_scheme);
            assert!(tokens.contains(&"authorization".to_string()), "{tokens:?}");
            assert!(tokens.contains(&"origin".to_string()), "{tokens:?}");
        }

        let res_denied = r
            .clone()
            .oneshot(
                Request::get("/v1/health")
                    .header(header::AUTHORIZATION, "Bearer web-key")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_denied.status(), StatusCode::OK);
        assert!(res_denied.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        let tokens = vary_tokens(&res_denied);
        assert!(tokens.contains(&"authorization".to_string()), "{tokens:?}");
        assert!(tokens.contains(&"origin".to_string()), "{tokens:?}");

        let res = r
            .clone()
            .oneshot(
                Request::get("/v1/health")
                    .header(header::AUTHORIZATION, "Bearer web-key")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");
        let tokens = vary_tokens(&res);
        assert!(tokens.contains(&"authorization".to_string()), "{tokens:?}");
        assert!(tokens.contains(&"origin".to_string()), "{tokens:?}");
    }
}
