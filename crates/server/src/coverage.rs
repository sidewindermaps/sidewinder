//! `GET /v1/coverage`: optional-key, unmetered, audience-filtered coverage lookup for
//! a point (`?at=lng,lat`), the world (no query), or one region (`?region=…`).
//!
//! Routing and transit fragments are precomputed once per audience and driving
//! grant when the server initializes (`CoverageCache`); mounted families
//! contribute their latest published coverage blocks in memory
//! (`Family::coverage_point` and `Family::coverage_regions`), with no worker
//! wait and no disk I/O.

use crate::clients::Access;
use crate::{App, Map, Problem};
use axum::Extension;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const UNAVAILABLE: &[u8] = br#"{"available":false}"#;
const PROFILES: &[&str] = &["bike", "foot"];
const PROFILES_WITH_CAR: &[&str] = &["bike", "foot", "car"];
const CACHE_CONTROL: &str = "private, max-age=300";

fn profiles(drives: bool, has_car: bool) -> &'static [&'static str] {
    if drives && has_car { PROFILES_WITH_CAR } else { PROFILES }
}

fn audience_idx(access: Access) -> usize {
    match access {
        Access::Public => 0,
        Access::Internal => 1,
    }
}

/// Mounted families' blocks for a point lookup (`GET /v1/coverage?at=lng,lat`).
///
/// Each entry is a top-level block name (for example `"places"` or `"geocode"`)
/// paired with its JSON object (`{"available": true, ...}` or `{"available": false}`).
#[derive(Default)]
pub struct CoveragePoint {
    blocks: Vec<(&'static str, Value)>,
}

impl CoveragePoint {
    /// Inserts or replaces a family's coverage block for the queried point.
    /// Reserved core keys (`at`, `routing`, `transit`, `engine`) are ignored.
    pub fn insert(&mut self, name: &'static str, value: Value) {
        if matches!(name, "at" | "routing" | "transit" | "engine") {
            return;
        }
        match self.blocks.iter_mut().find(|(k, _)| *k == name) {
            Some((_, existing)) => *existing = value,
            None => self.blocks.push((name, value)),
        }
    }
}

/// Mounted families' per-region blocks for world and single-region coverage
/// (`GET /v1/coverage` and `GET /v1/coverage?region=<name>`).
#[derive(Default)]
pub struct CoverageRegions {
    regions: BTreeMap<String, Vec<(&'static str, Value)>>,
    defaults: Vec<&'static str>,
}

impl CoverageRegions {
    /// Declares a block name provided by an active family so regions served by
    /// routing, transit, or another family that this family does not cover
    /// receive `{"available": false}` under `name`, without creating phantom
    /// regions for unknown `?region=` queries.
    pub fn declare(&mut self, name: &'static str) {
        if !matches!(name, "routing" | "transit") && !self.defaults.contains(&name) {
            self.defaults.push(name);
        }
    }

    /// Inserts or replaces a family's coverage block for `region` under `name`,
    /// implicitly declaring `name`. Reserved core keys (`routing`, `transit`)
    /// are ignored.
    pub fn insert(&mut self, region: impl Into<String>, name: &'static str, value: Value) {
        if matches!(name, "routing" | "transit") {
            return;
        }
        self.declare(name);
        let entries = self.regions.entry(region.into()).or_default();
        match entries.iter_mut().find(|(k, _)| *k == name) {
            Some((_, existing)) => *existing = value,
            None => entries.push((name, value)),
        }
    }

    fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.defaults.is_empty()
    }
}

/// Precomputed point fragments for one loaded `Map` (indexed parallel to `App::maps`).
struct MapPointCache {
    /// Indexed by `usize::from(drives)`.
    routing_point: [Vec<u8>; 2],
    /// Indexed by `audience_idx(access)`.
    transit_point: [Vec<u8>; 2],
}

/// Precomputed region fragments for one distinct map region name.
struct RegionCache {
    region: String,
    /// `{"routing":<routing>,"transit":<transit>` without the closing `}`,
    /// indexed by `[audience_idx(access)][usize::from(drives)][usize::from(rows)]`.
    region_base: [[[Vec<u8>; 2]; 2]; 2],
}

/// Immutable per-audience and per-driving JSON fragments prepared once when maps load.
pub(crate) struct CoverageCache {
    maps: Vec<MapPointCache>,
    regions: Vec<RegionCache>,
    region_index: HashMap<String, usize>,
    /// Complete world responses when no mounted family contributes blocks,
    /// indexed by `[audience_idx(access)][usize::from(drives)][usize::from(rows)]`.
    world_only: [[[Bytes; 2]; 2]; 2],
    /// `,"engine":{"name":"sidewinder","version":"..."}}`.
    engine_suffix: Vec<u8>,
}

impl CoverageCache {
    pub(crate) fn new(maps: &[Map], transit: bool) -> Self {
        let mut engine_suffix = Vec::from(br#","engine":"#.as_slice());
        serde_json::to_writer(&mut engine_suffix, &json!({"name": "sidewinder", "version": env!("CARGO_PKG_VERSION")})).expect("coverage engine suffix");
        engine_suffix.push(b'}');

        let mut map_points = Vec::with_capacity(maps.len());
        let mut regions = Vec::new();
        let mut region_index = HashMap::new();

        for m in maps {
            let routing_available = !m.coverage.is_empty();
            let has_car = !m.g.car_ways.is_empty();
            let routing_point = [false, true].map(|drives| {
                if routing_available {
                    serde_json::to_vec(&json!({
                        "available": true,
                        "region": m.region,
                        "profiles": profiles(drives, has_car),
                        "builtAt": m.built_at,
                        "osmAsOf": m.osm_as_of,
                    }))
                    .expect("routing point coverage")
                } else {
                    UNAVAILABLE.to_vec()
                }
            });
            let routing_region = [false, true].map(|drives| {
                if routing_available {
                    serde_json::to_vec(&json!({
                        "available": true,
                        "profiles": profiles(drives, has_car),
                        "builtAt": m.built_at,
                        "osmAsOf": m.osm_as_of,
                        "bbox": m.coverage.bbox(),
                    }))
                    .expect("routing region coverage")
                } else {
                    UNAVAILABLE.to_vec()
                }
            });

            let mut transit_point = [Vec::new(), Vec::new()];
            let mut region_base: [[[Vec<u8>; 2]; 2]; 2] = Default::default();
            for access in [Access::Public, Access::Internal] {
                let a = audience_idx(access);
                let tr_view = transit.then_some(m.transit.as_deref()).flatten().map(|t| (t, t.audience(access)));
                let has_transit = tr_view.is_some_and(|(_, v)| !v.coverage.is_empty());

                transit_point[a] = if let Some((t, v)) = tr_view
                    && has_transit
                {
                    serde_json::to_vec(&json!({
                        "available": true,
                        "region": m.region,
                        "validUntil": v.valid_until,
                        "builtAt": t.tt.meta["builtAt"],
                    }))
                    .expect("transit point coverage")
                } else {
                    UNAVAILABLE.to_vec()
                };

                for (r, with_rows) in [(0, false), (1, true)] {
                    let transit_region = if let Some((t, v)) = tr_view
                        && has_transit
                    {
                        if with_rows {
                            serde_json::to_vec(&json!({
                                "available": true,
                                "builtAt": t.tt.meta["builtAt"],
                                "validUntil": v.valid_until,
                                "feeds": v.feed_ids,
                                "bbox": v.coverage.bbox(),
                                "cell": v.coverage.cell(),
                                "rows": v.coverage.rows(),
                            }))
                            .expect("transit region coverage with rows")
                        } else {
                            serde_json::to_vec(&json!({
                                "available": true,
                                "builtAt": t.tt.meta["builtAt"],
                                "validUntil": v.valid_until,
                                "feeds": v.feed_ids,
                                "bbox": v.coverage.bbox(),
                            }))
                            .expect("transit region coverage")
                        }
                    } else {
                        UNAVAILABLE.to_vec()
                    };

                    for d in [0, 1] {
                        let mut prefix = Vec::with_capacity(24 + routing_region[d].len() + transit_region.len());
                        prefix.extend_from_slice(br#"{"routing":"#);
                        prefix.extend_from_slice(&routing_region[d]);
                        prefix.extend_from_slice(br#","transit":"#);
                        prefix.extend_from_slice(&transit_region);
                        region_base[a][d][r] = prefix;
                    }
                }
            }

            map_points.push(MapPointCache { routing_point, transit_point });
            if !region_index.contains_key(&m.region) {
                let idx = regions.len();
                region_index.insert(m.region.clone(), idx);
                regions.push(RegionCache {
                    region: m.region.clone(),
                    region_base,
                });
            }
        }

        let empty = CoverageRegions::default();
        let world_only = [0, 1].map(|a| {
            [0, 1].map(|d| {
                [0, 1].map(|r| {
                    let mut out = Vec::new();
                    out.extend_from_slice(br#"{"regions":{"#);
                    for (i, entry) in regions.iter().enumerate() {
                        if i > 0 {
                            out.push(b',');
                        }
                        write_region(&mut out, &entry.region, Some(&entry.region_base[a][d][r]), &empty);
                    }
                    out.push(b'}');
                    out.extend_from_slice(&engine_suffix);
                    Bytes::from(out)
                })
            })
        });

        Self {
            maps: map_points,
            regions,
            region_index,
            world_only,
            engine_suffix,
        }
    }

    pub(crate) fn point(&self, app: &App, access: Access, drives: bool, at: [f64; 2]) -> Bytes {
        let routing_idx = app
            .maps
            .iter()
            .enumerate()
            .filter(|(_, m)| m.holds(at))
            .find(|(_, m)| m.owns(at))
            .or_else(|| app.maps.iter().enumerate().find(|(_, m)| m.holds(at)))
            .map(|(i, _)| i);

        let transit_idx = app
            .transit
            .then(|| {
                let has_transit = |m: &Map| m.transit.as_ref().is_some_and(|t| t.holds_for(access, at));
                app.maps
                    .iter()
                    .enumerate()
                    .find(|(_, m)| has_transit(m) && m.owns(at))
                    .or_else(|| app.maps.iter().enumerate().find(|(_, m)| has_transit(m)))
                    .map(|(i, _)| i)
            })
            .flatten();

        let mut extra = CoveragePoint::default();
        for f in &app.families {
            f.family.coverage_point(access, at, &mut extra);
        }

        let (a, d) = (audience_idx(access), usize::from(drives));
        let routing_bytes = routing_idx.map_or(UNAVAILABLE, |i| self.maps[i].routing_point[d].as_slice());
        let transit_bytes = transit_idx.map_or(UNAVAILABLE, |i| self.maps[i].transit_point[a].as_slice());

        let mut out = Vec::with_capacity(128 + routing_bytes.len() + transit_bytes.len() + self.engine_suffix.len());
        out.extend_from_slice(br#"{"at":"#);
        serde_json::to_writer(&mut out, &at).expect("coverage at");
        out.extend_from_slice(br#","routing":"#);
        out.extend_from_slice(routing_bytes);
        out.extend_from_slice(br#","transit":"#);
        out.extend_from_slice(transit_bytes);
        for (name, value) in &extra.blocks {
            out.push(b',');
            serde_json::to_writer(&mut out, name).expect("coverage block name");
            out.push(b':');
            serde_json::to_writer(&mut out, value).expect("coverage block value");
        }
        out.extend_from_slice(&self.engine_suffix);
        out.into()
    }

    pub(crate) fn world(&self, app: &App, access: Access, drives: bool, rows: bool) -> Bytes {
        let (a, d, r) = (audience_idx(access), usize::from(drives), usize::from(rows));
        if app.families.is_empty() {
            return self.world_only[a][d][r].clone();
        }
        let mut extra = CoverageRegions::default();
        for f in &app.families {
            f.family.coverage_regions(access, None, &mut extra);
        }
        if extra.is_empty() {
            return self.world_only[a][d][r].clone();
        }
        let mut out = Vec::with_capacity(self.world_only[a][d][r].len() + (self.regions.len() + extra.regions.len()) * 128);
        out.extend_from_slice(br#"{"regions":{"#);
        let mut first = true;
        for entry in &self.regions {
            if !first {
                out.push(b',');
            }
            first = false;
            write_region(&mut out, &entry.region, Some(&entry.region_base[a][d][r]), &extra);
        }
        for region in extra.regions.keys() {
            if self.region_index.contains_key(region) {
                continue;
            }
            if !first {
                out.push(b',');
            }
            first = false;
            write_region(&mut out, region, None, &extra);
        }
        out.push(b'}');
        out.extend_from_slice(&self.engine_suffix);
        out.into()
    }

    pub(crate) fn region(&self, app: &App, access: Access, drives: bool, region: &str, rows: bool) -> Option<Bytes> {
        let (a, d, r) = (audience_idx(access), usize::from(drives), usize::from(rows));
        let map_entry = self.region_index.get(region).map(|&i| &self.regions[i]);
        let mut extra = CoverageRegions::default();
        for f in &app.families {
            f.family.coverage_regions(access, Some(region), &mut extra);
        }
        if map_entry.is_none() && !extra.regions.contains_key(region) {
            return None;
        }
        let base = map_entry.map(|e| e.region_base[a][d][r].as_slice());
        let mut out = Vec::with_capacity(base.map_or(96, <[u8]>::len) + self.engine_suffix.len() + 128);
        out.extend_from_slice(br#"{"regions":{"#);
        write_region(&mut out, region, base, &extra);
        out.push(b'}');
        out.extend_from_slice(&self.engine_suffix);
        Some(out.into())
    }
}

fn write_region(out: &mut Vec<u8>, region: &str, base: Option<&[u8]>, extra: &CoverageRegions) {
    serde_json::to_writer(&mut *out, region).expect("coverage region name");
    out.push(b':');
    match base {
        Some(prefix) => out.extend_from_slice(prefix),
        None => out.extend_from_slice(br#"{"routing":{"available":false},"transit":{"available":false}"#),
    }
    let family_blocks = extra.regions.get(region);
    for &name in &extra.defaults {
        out.push(b',');
        serde_json::to_writer(&mut *out, name).expect("coverage block name");
        out.push(b':');
        match family_blocks.and_then(|bs| bs.iter().find(|(k, _)| *k == name)) {
            Some((_, value)) => serde_json::to_writer(&mut *out, value).expect("coverage block value"),
            None => out.extend_from_slice(UNAVAILABLE),
        }
    }
    out.push(b'}');
}

enum CoverageQuery {
    Point([f64; 2]),
    World { rows: bool },
    Region { name: String, rows: bool },
}

fn parse_query(params: &[(String, String)]) -> Result<CoverageQuery, Problem> {
    let mut at: Option<&str> = None;
    let mut region: Option<&str> = None;
    let mut rows: Option<&str> = None;
    for (k, v) in params {
        match k.as_str() {
            "at" => {
                if at.replace(v.as_str()).is_some() {
                    return Err(Problem::bad("at may only be sent once."));
                }
            }
            "region" => {
                if region.replace(v.as_str()).is_some() {
                    return Err(Problem::bad("region may only be sent once."));
                }
            }
            "rows" => {
                if rows.replace(v.as_str()).is_some() {
                    return Err(Problem::bad("rows may only be sent once."));
                }
            }
            other if other.len() <= 64 && !other.chars().any(char::is_control) => {
                return Err(Problem::bad(format!("There's no parameter called {other}.")));
            }
            _ => return Err(Problem::bad("There's an unknown query parameter.")),
        }
    }
    if let Some(raw_at) = at {
        if region.is_some() {
            return Err(Problem::bad("at cannot be combined with region."));
        }
        if rows.is_some() {
            return Err(Problem::bad("at cannot be combined with rows."));
        }
        let mut p = crate::transit::parse_at(raw_at)?;
        for v in &mut p {
            if *v == 0.0 {
                *v = 0.0;
            }
        }
        return Ok(CoverageQuery::Point(p));
    }
    let include_rows = match rows {
        None => false,
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        Some(_) => return Err(Problem::bad("rows is 1 or 0.")),
    };
    match region {
        None => Ok(CoverageQuery::World { rows: include_rows }),
        Some("") => Err(Problem::bad("region cannot be empty.")),
        Some(name) => Ok(CoverageQuery::Region {
            name: name.to_string(),
            rows: include_rows,
        }),
    }
}

fn ok_response(bytes: Bytes) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, CACHE_CONTROL),
            (header::VARY, "Authorization"),
        ],
        bytes,
    )
        .into_response()
}

pub(crate) async fn coverage_handler(
    State(app): State<Arc<App>>,
    Extension(crate::gates::Grant { access, drives, .. }): Extension<crate::gates::Grant>,
    q: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Response {
    let Query(params) = match q {
        Ok(q) => q,
        Err(e) => return crate::answer(Err(Problem::bad(format!("Couldn't read that request: {}", e.body_text())))),
    };
    let query = match parse_query(&params) {
        Ok(q) => q,
        Err(p) => return crate::answer(Err(p)),
    };
    let cache = app.coverage_cache();
    match query {
        CoverageQuery::Point(at) => ok_response(cache.point(&app, access, drives, at)),
        CoverageQuery::World { rows } => ok_response(cache.world(&app, access, drives, rows)),
        CoverageQuery::Region { name, rows } => match cache.region(&app, access, drives, &name, rows) {
            Some(bytes) => ok_response(bytes),
            None => crate::answer(Err(Problem::new(404, "not_found", "There's no such region."))),
        },
    }
}

impl App {
    pub(crate) fn coverage_cache(&self) -> &Arc<CoverageCache> {
        self.coverage.get_or_init(|| Arc::new(CoverageCache::new(&self.maps, self.transit)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::family::{Family, Mount};
    use crate::test_util::{Temp, fixture_graph};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    struct MockFamily {
        calls: AtomicUsize,
    }

    impl Family for MockFamily {
        fn mount(self: Arc<Self>, _m: &mut Mount) {}

        fn coverage_point(&self, access: Access, at: [f64; 2], blocks: &mut CoveragePoint) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if (-91.0..=-90.0).contains(&at[0]) && (38.0..=39.0).contains(&at[1]) {
                blocks.insert(
                    "places",
                    json!({
                        "available": true,
                        "region": "north-america",
                        "builtAt": "2026-11-05T08:30:42Z",
                        "audience": if access == Access::Internal { "internal" } else { "public" },
                    }),
                );
            } else {
                blocks.insert("places", json!({"available": false}));
            }
            // Attempt to clobber a reserved core key must be ignored.
            blocks.insert("routing", json!({"available": false}));
        }

        fn coverage_regions(&self, access: Access, region: Option<&str>, blocks: &mut CoverageRegions) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            blocks.declare("places");
            let audience = if access == Access::Internal { "internal" } else { "public" };
            if region.is_none() || region == Some("north-america") {
                blocks.insert(
                    "north-america",
                    "places",
                    json!({"available": true, "builtAt": "2026-11-05T08:30:42Z", "bbox": [-91.0, 38.0, -90.0, 39.0], "audience": audience}),
                );
            }
            if region.is_none() || region == Some("family-only") {
                blocks.insert(
                    "family-only",
                    "places",
                    json!({"available": true, "builtAt": "2026-11-06T00:00:00Z", "bbox": [10.0, 10.0, 11.0, 11.0], "audience": audience}),
                );
            }
            blocks.insert("north-america", "routing", json!({"available": false}));
        }
    }

    async fn get_json(r: &axum::Router, uri: &str, key: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut req = Request::get(uri);
        if let Some(k) = key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {k}"));
        }
        let res = r.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn family_coverage_blocks_splice_into_point_world_and_region_views() {
        let g = fixture_graph();
        let family = Arc::new(MockFamily { calls: AtomicUsize::new(0) });
        let t = Temp::new();
        let mut store = crate::clients::Store::defaults();
        store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
        store.add_hash("pub", crate::clients::hash("pub-key")).unwrap();
        store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
        store.add_hash("int", crate::clients::hash("int-key")).unwrap();
        store.write(&t.store()).unwrap();

        let app = Arc::new(
            App::of(Map::new(g).with_region("north-america"))
                .with_map(Map::new(g).with_region("europe"))
                .mount(family.clone())
                .with_clients(t.store())
                .unwrap(),
        );
        let r = crate::router(app);

        // Point inside covered region: routing + transit + family's places block + engine.
        let (status, headers, body) = get_json(&r, "/v1/coverage?at=-90.25,38.60", Some("pub-key")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers[header::CACHE_CONTROL], CACHE_CONTROL);
        assert_eq!(headers[header::VARY], "Authorization");
        assert_eq!(body["at"], json!([-90.25, 38.6]));
        assert_eq!(body["routing"]["available"], true);
        assert_eq!(body["routing"]["region"], "north-america");
        assert_eq!(body["routing"]["profiles"], json!(["bike", "foot"]));
        assert_eq!(body["transit"], json!({"available": false}));
        assert_eq!(body["places"]["available"], true);
        assert_eq!(body["places"]["audience"], "public");
        assert_eq!(body["engine"], json!({"name": "sidewinder", "version": env!("CARGO_PKG_VERSION")}));

        // Point inside covered region with internal (driving) key includes "car".
        let (status, _, body) = get_json(&r, "/v1/coverage?at=-90.25,38.60", Some("int-key")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["routing"]["profiles"], json!(["bike", "foot", "car"]));

        // Point outside covered region: all blocks return available: false.
        let (status, _, body) = get_json(&r, "/v1/coverage?at=10.0,10.0", Some("int-key")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["routing"], json!({"available": false}));
        assert_eq!(body["transit"], json!({"available": false}));
        assert_eq!(body["places"], json!({"available": false}));

        // World view includes map regions (with europe getting places available: false) and family-only region.
        let (status, _, world) = get_json(&r, "/v1/coverage", Some("int-key")).await;
        assert_eq!(status, StatusCode::OK, "{world}");
        assert_eq!(world["regions"]["north-america"]["routing"]["available"], true);
        assert_eq!(world["regions"]["north-america"]["routing"]["profiles"], json!(["bike", "foot", "car"]));
        assert_eq!(world["regions"]["north-america"]["places"]["available"], true);
        assert_eq!(world["regions"]["north-america"]["places"]["audience"], "internal");
        assert_eq!(world["regions"]["europe"]["routing"]["available"], true);
        assert_eq!(world["regions"]["europe"]["routing"]["profiles"], json!(["bike", "foot", "car"]));
        assert_eq!(world["regions"]["europe"]["places"], json!({"available": false}));
        assert_eq!(world["regions"]["family-only"]["routing"], json!({"available": false}));
        assert_eq!(world["regions"]["family-only"]["transit"], json!({"available": false}));
        assert_eq!(world["regions"]["family-only"]["places"]["available"], true);

        let (status, _, pub_world) = get_json(&r, "/v1/coverage", Some("pub-key")).await;
        assert_eq!(status, StatusCode::OK, "{pub_world}");
        assert_eq!(pub_world["regions"]["north-america"]["routing"]["profiles"], json!(["bike", "foot"]));
        assert_eq!(pub_world["regions"]["europe"]["routing"]["profiles"], json!(["bike", "foot"]));

        // Single-region query for family-only region returns 200; unknown region returns 404 (not created by declare).
        let (status, _, fam) = get_json(&r, "/v1/coverage?region=family-only", Some("pub-key")).await;
        assert_eq!(status, StatusCode::OK, "{fam}");
        assert_eq!(fam["regions"].as_object().unwrap().len(), 1);
        assert_eq!(fam["regions"]["family-only"]["places"]["available"], true);

        let (status, headers, missing) = get_json(&r, "/v1/coverage?region=unknown", Some("pub-key")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        assert_eq!(missing["code"], "not_found");
        assert!(headers.get(header::CACHE_CONTROL).is_none());

        assert!(family.calls.load(Ordering::Relaxed) >= 5);
    }

    #[tokio::test]
    async fn query_validation_rejects_malformed_and_conflicting_params() {
        let app = Arc::new(App::new(fixture_graph()));
        let r = crate::router(app);
        for bad in [
            "/v1/coverage?at=",
            "/v1/coverage?at=1",
            "/v1/coverage?at=1,2,3",
            "/v1/coverage?at=abc,def",
            "/v1/coverage?at=NaN,0",
            "/v1/coverage?at=inf,0",
            "/v1/coverage?at=0,-inf",
            "/v1/coverage?at=180.1,0",
            "/v1/coverage?at=-180.1,0",
            "/v1/coverage?at=0,90.1",
            "/v1/coverage?at=0,-90.1",
            "/v1/coverage?at=-90.25,38.60&region=north-america",
            "/v1/coverage?at=-90.25,38.60&rows=1",
            "/v1/coverage?at=-90.25,38.60&rows=0",
            "/v1/coverage?rows=2",
            "/v1/coverage?rows=yes",
            "/v1/coverage?rows=",
            "/v1/coverage?region=",
            "/v1/coverage?unknown=1",
            "/v1/coverage?region=a&region=b",
            "/v1/coverage?rows=1&rows=0",
            "/v1/coverage?at=0,0&at=1,1",
            "/v1/coverage?at=%FF",
        ] {
            let (status, headers, body) = get_json(&r, bad, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
            assert_eq!(body["code"], "bad_request", "{bad}: {body}");
            assert!(headers.get(header::CACHE_CONTROL).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn handler_without_grant_extension_fails_closed() {
        let dev = Arc::new(App::new(fixture_graph()));
        let bare = axum::Router::new()
            .route(crate::paths::COVERAGE, axum::routing::get(coverage_handler))
            .with_state(dev);
        let res = bare.oneshot(Request::get("/v1/coverage").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn vary_tokens(headers: &axum::http::HeaderMap) -> Vec<String> {
        headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect()
    }

    fn split_transit(dir: &Temp, g: &'static sidewinder_core::graph::Graph, name: &str) -> crate::Transit {
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
        let mut t = sidewinder_transit::build::region(
            &ledger,
            "fixture",
            &fixtures.join("transit"),
            g,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            false,
        )
        .unwrap();
        for f in t.meta["feeds"].as_array_mut().unwrap() {
            if f["id"] == "quirks" {
                f["clients"] = json!("internal");
            }
        }
        let path = dir.0.join(format!("{name}.transit"));
        t.write(&path).unwrap();
        crate::Transit::load(&path, g).unwrap()
    }

    #[tokio::test]
    async fn coverage_is_keyless_for_public_metadata_and_tracks_driving_offer() {
        use crate::admission::{Keys, Presented, Who};
        use crate::clients::{ClientKeys, Store, hash};
        use crate::gates::Capability;

        let g = fixture_graph();
        let t = Temp::new();
        let mut store = Store::defaults();
        store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
        store.add_hash("pub", hash("pub-key")).unwrap();
        store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
        store.add_hash("int", hash("int-key")).unwrap();
        store.add("web".into(), "Web".into(), "standard".into()).unwrap();
        store
            .add_hash_with_origins("web", hash("web-key"), vec!["https://app.example.com".into()])
            .unwrap();
        store.write(&t.store()).unwrap();

        let family = Arc::new(MockFamily { calls: AtomicUsize::new(0) });
        let tr = split_transit(&t, g, "cov-split");
        let app = Arc::new(
            App::of(Map::new(g).with_region("north-america").with_transit(tr))
                .with_transit()
                .mount(family.clone())
                .with_clients(t.store())
                .unwrap(),
        );
        let r = crate::router(app);

        // Keyless on keyed server without driving offer -> 200, Access::Public, no car.
        let (status, headers, body) = get_json(&r, "/v1/coverage", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers[header::CACHE_CONTROL], CACHE_CONTROL);
        assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        let vary = vary_tokens(&headers);
        assert!(vary.contains(&"authorization".to_string()), "{vary:?}");
        assert!(vary.contains(&"origin".to_string()), "{vary:?}");
        let na = &body["regions"]["north-america"];
        assert_eq!(na["routing"]["profiles"], json!(["bike", "foot"]));
        assert_eq!(na["transit"]["feeds"], json!(["synthetic-metro"]));
        assert_eq!(na["places"]["audience"], "public");

        // Internal key still sees internal feed, internal family audience, and car.
        let (status, headers, int_body) = get_json(&r, "/v1/coverage", Some("int-key")).await;
        assert_eq!(status, StatusCode::OK, "{int_body}");
        assert_eq!(vary_tokens(&headers), vec!["authorization"]);
        let int_na = &int_body["regions"]["north-america"];
        assert_eq!(int_na["routing"]["profiles"], json!(["bike", "foot", "car"]));
        assert_eq!(int_na["transit"]["feeds"], json!(["synthetic-metro", "quirks"]));
        assert_eq!(int_na["places"]["audience"], "internal");

        // Keyless with valid https:// (or loopback/capacitor) Origin -> ACAO: * and Vary: Authorization + Origin.
        for origin in ["https://app.example.com", "http://localhost:8080", "capacitor://localhost"] {
            let res = r
                .clone()
                .oneshot(Request::get("/v1/coverage").header(header::ORIGIN, origin).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*", "{origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(), "{origin}");
            let vary = vary_tokens(res.headers());
            assert!(vary.contains(&"authorization".to_string()), "{origin}: {vary:?}");
            assert!(vary.contains(&"origin".to_string()), "{origin}: {vary:?}");
        }

        // Keyless with disallowed or malformed Origin -> no ACAO, still Vary: Authorization + Origin.
        for origin in ["ftp://example.com", "javascript://alert(1)", "capacitor://evil.example", "null"] {
            let res = r
                .clone()
                .oneshot(Request::get("/v1/coverage").header(header::ORIGIN, origin).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{origin}");
            let vary = vary_tokens(res.headers());
            assert!(vary.contains(&"authorization".to_string()), "{origin}: {vary:?}");
            assert!(vary.contains(&"origin".to_string()), "{origin}: {vary:?}");
        }

        // Invalid or duplicate Authorization -> 401 without ACAO.
        for bad in ["Bearer wrong", "Bearer ", "", "Basic int-key"] {
            let res = r
                .clone()
                .oneshot(
                    Request::get("/v1/coverage")
                        .header(header::AUTHORIZATION, bad)
                        .header(header::ORIGIN, "https://app.example.com")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{bad:?}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{bad:?}");
        }
        let dup = r
            .clone()
            .oneshot(
                Request::get("/v1/coverage")
                    .header(header::AUTHORIZATION, "Bearer int-key")
                    .header(header::AUTHORIZATION, "Bearer pub-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup.status(), StatusCode::UNAUTHORIZED);

        // Browser key: denied/missing origin -> 403 origin_not_allowed; allowed origin echoes origin.
        let ok_web = r
            .clone()
            .oneshot(
                Request::get("/v1/coverage")
                    .header(header::AUTHORIZATION, "Bearer web-key")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_web.status(), StatusCode::OK);
        assert_eq!(ok_web.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");
        let vary = vary_tokens(ok_web.headers());
        assert!(vary.contains(&"authorization".to_string()), "{vary:?}");
        assert!(vary.contains(&"origin".to_string()), "{vary:?}");

        for origin in [Some("https://evil.example"), None] {
            let mut req = Request::get("/v1/coverage").header(header::AUTHORIZATION, "Bearer web-key");
            if let Some(o) = origin {
                req = req.header(header::ORIGIN, o);
            }
            let res = r.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin:?}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{origin:?}");
            let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["code"], "origin_not_allowed", "{origin:?}");
        }

        // Keyed server whose key source offers DRIVING: keyless gets car while staying Access::Public;
        // a non-driving public key still gets only ["bike", "foot"].
        struct OfferingDriving(Arc<ClientKeys>);
        impl Keys for OfferingDriving {
            fn identify(&self, key: &Presented) -> Who {
                self.0.identify(key)
            }
            fn open(&self) -> bool {
                self.0.open()
            }
            fn offers(&self, cap: Capability) -> bool {
                cap == Capability::DRIVING
            }
        }
        let offered_base = App::of(Map::new(g).with_region("north-america").with_transit(split_transit(&t, g, "cov-offered")))
            .with_transit()
            .mount(family)
            .with_clients(t.store())
            .unwrap();
        let wrapper = Arc::new(OfferingDriving(offered_base.client_keys().clone()));
        let offered_r = crate::router(Arc::new(offered_base.with_key_source(wrapper)));

        let (status, _, offered_anon) = get_json(&offered_r, "/v1/coverage", None).await;
        assert_eq!(status, StatusCode::OK, "{offered_anon}");
        let na = &offered_anon["regions"]["north-america"];
        assert_eq!(na["routing"]["profiles"], json!(["bike", "foot", "car"]));
        assert_eq!(na["transit"]["feeds"], json!(["synthetic-metro"]));
        assert_eq!(na["places"]["audience"], "public");

        let (status, _, offered_pub_key) = get_json(&offered_r, "/v1/coverage", Some("pub-key")).await;
        assert_eq!(status, StatusCode::OK, "{offered_pub_key}");
        assert_eq!(offered_pub_key["regions"]["north-america"]["routing"]["profiles"], json!(["bike", "foot"]));
    }
}
