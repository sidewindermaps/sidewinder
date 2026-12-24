//! Transit behind `--transit`: `POST /v1/transit`, `GET /v1/transit/board`,
//! `GET /v1/transit/sources`, `POST /v1/transit/last-departure`, and each
//! map's `transit` in health. The way to the stops and from them is the
//! rider's own: one tree out from the start and one into the finish, in the
//! request's mode, kind of route and settings; the legs in the answer are
//! routed as `/v1/route` routes them.
//!
//! Here: the timetable as served (`Transit`), the endpoints' routes and
//! what their answers share. `trip`: `POST /v1/transit`. `board`: the
//! board, the sources and the last departure. The submodules share these
//! imports.

use crate::journey::ways::{AT_STOP_M, Ends, LEG_WORK, StreetPreferences, TransitEndsCtx, TransitEndsWalk, TransitWayAsk, Way, round_point, way_leg};
use crate::{App, Map, Problem, off_map, paths, point, stopped};
use anyhow::{Context, Result, bail};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::coverage::Coverage;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::preferences::Resolved;
use sidewinder_core::search::SearchControl;
use sidewinder_transit::bikes::{self, FeedRules};
use sidewinder_transit::raptor::{Journey, Leg, Raptor};
use sidewinder_transit::tt::Timetable;
use sidewinder_transit::{link, names, plan};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

mod board;
mod trip;
pub use board::LastDepartureBody;
use board::{last_departure_handler, transit_board_handler, transit_sources_handler};
use trip::transit_handler;
pub use trip::{TransitBody, pace};

/// Feeds are open to public keys by default (absent, null, or `"public"`).
/// Explicit `"internal"` (or any unrecognized non-null value) restricts the
/// feed to internal keys.
fn public_feed(feed: &Value) -> bool {
    match feed.get("clients") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "public",
        Some(_) => false,
    }
}

/// The way to or from the rides: at most this long by default, and on foot
/// this long when nothing is found within it.
const ACCESS_S: f64 = 20.0 * 60.0;
const ACCESS_WIDE_S: f64 = 45.0 * 60.0;
/// How much sooner a longer walk must get the rider there to be offered.
const WIDER_GAIN_S: i64 = 30 * 60;
/// And on foot, this long when nothing is found within 45 minutes (a long walk to rail).
const ACCESS_LONG_S: f64 = 75.0 * 60.0;
/// Getting on: finding the stop on foot, getting a bike to the platform (a client's BUFFER_S).
const BUFFER_FOOT_S: f64 = 60.0;
const BUFFER_BIKE_S: f64 = 180.0;
const RIDE_KINDS: [&str; 3] = ["train", "bus", "ferry"];
const NO_TRANSIT: &str = "There's no transit for that trip then.";
const CELL: f64 = 0.01;

/// Precomputed per-audience timetable coverage, validity window, and feed lists.
pub(crate) struct AudienceView {
    pub(crate) coverage: Coverage,
    pub(crate) valid_until: Option<String>,
    pub(crate) feed_ids: Vec<String>,
    pub(crate) sources: Vec<Value>,
}

fn feed_source_entry(f: &Value) -> Value {
    with_extras(
        f,
        json!({
            "id": f["id"], "name": f["name"], "credit": f["credit"], "licence": f["licence"]["kind"],
            "validFrom": f["validFrom"], "validTo": f["validTo"], "updatedAt": f["updatedAt"],
        }),
    )
}

fn build_audience_view(feeds: &[Value], public_only: bool, rows: &[[i32; 3]]) -> AudienceView {
    let mut visible = Vec::new();
    let mut feed_ids = Vec::new();
    let mut sources = Vec::new();
    for f in feeds {
        if !public_only || public_feed(f) {
            visible.push(f);
            if let Some(id) = f.get("id").and_then(Value::as_str) {
                feed_ids.push(id.to_string());
            }
            sources.push(feed_source_entry(f));
        }
    }
    let valid_until = sidewinder_transit::tt::valid_until(visible);
    AudienceView {
        coverage: Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, rows),
        valid_until,
        feed_ids,
        sources,
    }
}

/// A region's timetable, loaded beside its map.
pub struct Transit {
    pub tt: Timetable<'static>,
    rules: Vec<FeedRules>,
    /// Precomputed once at load; internal searches never read it.
    pub(crate) public_routes: Vec<bool>,
    zones: Vec<chrono_tz::Tz>,
    grid: HashMap<(i32, i32), Vec<u32>>,
    raptors: Mutex<Vec<Raptor>>,
    /// Built timetable coverage (`tt.coverage`) for `/v1/health` and routing.
    coverage: Coverage,
    /// Two-audience precomputed tables built in a single pass at load.
    internal: AudienceView,
    public: AudienceView,
    pub path: PathBuf,
}

/// `<graph>.transit`.
pub fn path_for(graph: &Path) -> PathBuf {
    PathBuf::from(format!("{}.transit", graph.display()))
}

impl Transit {
    /// Maps a timetable and checks it was linked against this map.
    pub fn load(path: &Path, g: &Graph) -> Result<Transit> {
        let tt = Timetable::load(path)?;
        let want = link::stamp(g);
        if tt.meta["map"] != want {
            bail!(
                "{} was linked against another map ({} here, {} in the timetable)",
                path.display(),
                want["hash"],
                tt.meta["map"]["hash"]
            );
        }
        tt.check_graph(g)?;
        let rules = tt.meta["bikeRules"]
            .as_array()
            .context("no bike rules")?
            .iter()
            .map(|b| FeedRules::compile(&serde_json::from_value(b.clone())?))
            .collect::<Result<Vec<_>>>()?;
        let zones = tt.meta["timeZones"]
            .as_array()
            .context("no time zones")?
            .iter()
            .map(|z| z.as_str().and_then(|s| s.parse().ok()).context("an unknown time zone"))
            .collect::<Result<Vec<_>>>()?;
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for s in 0..tt.stops.len() as u32 {
            let c = tt.coord(s);
            grid.entry(((c[1] / CELL).floor() as i32, (c[0] / CELL).floor() as i32)).or_default().push(s);
        }
        let cov_started = Instant::now();
        let feeds = tt.meta["feeds"].as_array().map_or(&[][..], Vec::as_slice);
        let public_feeds: Vec<bool> = feeds.iter().map(public_feed).collect();
        let audience_cov = tt.coverage_by_audience(sidewinder_transit::tt::COVERAGE_FROM_DAY, |feed| {
            public_feeds.get(feed as usize).copied().unwrap_or(false)
        });
        let internal = build_audience_view(feeds, false, &audience_cov.internal);
        let public = build_audience_view(feeds, true, &audience_cov.public);
        let coverage = Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, tt.coverage);
        let region = tt.meta["region"].as_str().unwrap_or("-");
        if audience_cov.internal.as_slice() != tt.coverage {
            eprintln!(
                "WARNING: transit coverage {region}: recomputed internal rows ({}) differ from stored tt.coverage ({})",
                audience_cov.internal.len(),
                tt.coverage.len()
            );
        }
        eprintln!(
            "transit coverage {region}: {} internal / {} public rows in {:.2} ms",
            audience_cov.internal.len(),
            audience_cov.public.len(),
            cov_started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(Transit {
            public_routes: audience_cov.public_routes,
            tt,
            rules,
            zones,
            grid,
            raptors: Mutex::new(Vec::new()),
            coverage,
            internal,
            public,
            path: path.to_path_buf(),
        })
    }

    #[cfg(test)]
    fn test_stub(tt: Timetable<'static>, grid: HashMap<(i32, i32), Vec<u32>>) -> Transit {
        let feeds = tt.meta["feeds"].as_array().map_or(&[][..], Vec::as_slice);
        let public_feeds: Vec<bool> = feeds.iter().map(public_feed).collect();
        let audience_cov = tt.coverage_by_audience(sidewinder_transit::tt::COVERAGE_FROM_DAY, |feed| {
            public_feeds.get(feed as usize).copied().unwrap_or(false)
        });
        let internal = build_audience_view(feeds, false, &audience_cov.internal);
        let public = build_audience_view(feeds, true, &audience_cov.public);
        Transit {
            public_routes: audience_cov.public_routes,
            tt,
            rules: vec![],
            zones: vec![],
            grid,
            raptors: Mutex::new(vec![]),
            coverage: Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, tt.coverage),
            internal,
            public,
            path: PathBuf::new(),
        }
    }

    /// Stops within `m` metres of a point, with their distance.
    pub fn near(&self, p: [f64; 2], m: f64) -> Vec<(u32, f64)> {
        let dy = (m / 111_000.0 / CELL).ceil() as i32;
        let dx = (m / (111_000.0 * p[1].to_radians().cos().max(0.05)) / CELL).ceil() as i32;
        let (cy, cx) = ((p[1] / CELL).floor() as i32, (p[0] / CELL).floor() as i32);
        let mut out = Vec::new();
        for y in cy - dy..=cy + dy {
            for x in cx - dx..=cx + dx {
                for &s in self.grid.get(&(y, x)).map_or(&[][..], |v| v) {
                    let d = graph::haversine(p, self.tt.coord(s));
                    if d <= m {
                        out.push((s, d));
                    }
                }
            }
        }
        out
    }

    pub fn holds(&self, p: [f64; 2]) -> bool {
        self.coverage.contains(p)
    }

    /// Whether this timetable covers `p` for callers with `access`.
    pub fn holds_for(&self, access: crate::clients::Access, p: [f64; 2]) -> bool {
        self.audience(access).coverage.contains(p)
    }

    /// Precomputed 0.1° coverage rows for callers with `access`.
    pub fn coverage_rows_for(&self, access: crate::clients::Access) -> &[[i32; 3]] {
        self.audience(access).coverage.rows()
    }

    /// Precomputed earliest `validTo` across feeds visible to `access`.
    pub fn valid_until_for(&self, access: crate::clients::Access) -> Option<&str> {
        self.audience(access).valid_until.as_deref()
    }

    pub(crate) fn audience(&self, access: crate::clients::Access) -> &AudienceView {
        match access {
            crate::clients::Access::Internal => &self.internal,
            crate::clients::Access::Public => &self.public,
        }
    }

    pub fn health(&self) -> Value {
        let meta = self.tt.meta;
        json!({
            "builtAt": meta["builtAt"],
            "validUntil": meta["validUntil"],
            "feeds": meta["feeds"].as_array().into_iter().flatten().map(|f| f["id"].clone()).collect::<Vec<_>>(),
            "coverage": self.coverage.to_json(),
        })
    }

    /// Transit health block filtered for `access`. Returns `None` for public
    /// callers when no feeds in this region are public so internal-only
    /// timetables disclose neither feed IDs nor coverage footprints.
    pub fn health_for(&self, access: crate::clients::Access) -> Option<Value> {
        match access {
            crate::clients::Access::Internal => Some(self.health()),
            crate::clients::Access::Public => {
                let view = &self.public;
                if view.feed_ids.is_empty() {
                    return None;
                }
                Some(json!({
                    "builtAt": self.tt.meta["builtAt"],
                    "validUntil": view.valid_until,
                    "feeds": view.feed_ids,
                    "coverage": view.coverage.to_json(),
                }))
            }
        }
    }

    fn sources(&self, access: crate::clients::Access) -> Value {
        let view = self.audience(access);
        json!({
            "builtAt": self.tt.meta["builtAt"],
            "validUntil": view.valid_until,
            "feeds": view.sources,
        })
    }

    fn zone(&self, stop: u32) -> chrono_tz::Tz {
        self.zones.get(self.tt.stops[stop as usize].tz as usize).copied().unwrap_or(chrono_tz::UTC)
    }

    fn name(&self, stop: u32) -> &'static str {
        self.tt.str(self.tt.stops[stop as usize].name)
    }
}

fn no_transit() -> Problem {
    Problem::new(422, "no_transit", NO_TRANSIT)
}

/// Selects the map serving transit at `at` for `access`, preferring maps whose
/// own area holds `at` (`m.owns(at)`) before falling back to any covering map.
/// When `fallback_any_audience` is true and no map covers `at` for `access`,
/// falls back to any map whose timetable covers `at` (again preferring `owns`)
/// so board / last-departure keep their empty / unknown response when all feeds
/// in the only covering region are held internal.
pub(super) fn pick_transit_point(maps: &[Map], access: crate::clients::Access, at: [f64; 2], fallback_any_audience: bool) -> Option<&Map> {
    let by = |pred: &dyn Fn(&Map) -> bool| maps.iter().find(|&m| pred(m) && m.owns(at)).or_else(|| maps.iter().find(|&m| pred(m)));
    by(&|m| m.holds(at) && m.transit.as_ref().is_some_and(|t| t.holds_for(access, at))).or_else(|| {
        if fallback_any_audience {
            by(&|m| m.holds(at) && m.transit.as_ref().is_some_and(|t| t.holds(at)))
        } else {
            None
        }
    })
}

/// Selects the map serving transit between `a` and `b` for `access`, preferring
/// maps owning `a`, then maps owning `b`, before falling back to any covering
/// map. When `fallback_any_audience` is true and no map covers either endpoint
/// for `access`, falls back to any map whose timetable covers either endpoint.
pub(super) fn pick_transit_pair(maps: &[Map], access: crate::clients::Access, a: [f64; 2], b: [f64; 2], fallback_any_audience: bool) -> Option<&Map> {
    let by = |pred: &dyn Fn(&Map) -> bool| {
        maps.iter()
            .find(|&m| pred(m) && m.owns(a))
            .or_else(|| maps.iter().find(|&m| pred(m) && m.owns(b)))
            .or_else(|| maps.iter().find(|&m| pred(m)))
    };
    by(&|m| m.holds(a) && m.holds(b) && m.transit.as_ref().is_some_and(|t| t.holds_for(access, a) || t.holds_for(access, b))).or_else(|| {
        if fallback_any_audience {
            by(&|m| m.holds(a) && m.holds(b) && m.transit.as_ref().is_some_and(|t| t.holds(a) || t.holds(b)))
        } else {
            None
        }
    })
}

/// The credits for these feeds (indexes into the timetable's feeds), in the
/// one shape (`credit::item`): `source` `transit:<feed>`, and `feed`, which
/// marks a timetable's credit. `notice`, and `url`, where its credit links,
/// only when set.
fn attribution(tt: &Timetable, feeds: &[u16]) -> Vec<Value> {
    feeds
        .iter()
        .filter_map(|&f| tt.meta["feeds"].get(f as usize))
        .filter_map(|f| {
            sidewinder_core::credit::item(&json!({
                "source": format!("transit:{}", f["id"].as_str().unwrap_or_default()), "feed": f["id"],
                "credit": f["credit"], "licence": f["licence"]["kind"], "updatedAt": f["updatedAt"],
                "notice": f["notice"], "url": f["creditUrl"],
            }))
        })
        .collect()
}

/// A feed's optional `notice`, and `url`, where its credit links, only when
/// set: `GET /v1/transit/sources`, which describes feeds, as it always has.
fn with_extras(feed: &Value, mut v: Value) -> Value {
    if let Some(notice) = feed["notice"].as_str() {
        v["notice"] = json!(notice);
    }
    if let Some(url) = feed["creditUrl"].as_str() {
        v["url"] = json!(url);
    }
    v
}

fn colour(c: u32) -> Value {
    if c == 0 { Value::Null } else { json!(format!("#{:06X}", c & 0xff_ffff)) }
}

/// "Blue Line to Civic Center" is toward "Civic Center".
fn toward(headsign: &str) -> String {
    if headsign.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("to ")) {
        return headsign[3..].to_string();
    }
    for (i, _) in headsign.char_indices() {
        if headsign.get(i..i + 4).is_some_and(|s| s.eq_ignore_ascii_case(" to ")) {
            return headsign[i + 4..].to_string();
        }
    }
    headsign.to_string()
}

/// The endpoints, added to the keyed router with --transit only.
pub(crate) fn routes(keyed: crate::Routes) -> crate::Routes {
    let endpoint = |path| crate::Endpoint::new(path, crate::admission::ROUTING).gated(crate::gates::Capability::TRANSIT);
    keyed
        .route(endpoint(paths::TRANSIT), post(transit_handler))
        .route(endpoint(paths::TRANSIT_BOARD).counting_gets(), get(transit_board_handler))
        .route(endpoint(paths::TRANSIT_LAST_DEPARTURE), post(last_departure_handler))
        .route(endpoint(paths::TRANSIT_SOURCES).get().optional_key(), get(transit_sources_handler))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardQuery {
    pub at: String,
    pub time: Option<String>,
    pub radius: Option<f64>,
}

pub fn parse_at(at: &str) -> Result<[f64; 2], Problem> {
    let mut it = at.split(',').map(|v| v.trim().parse::<f64>());
    match (it.next(), it.next(), it.next()) {
        (Some(Ok(lng)), Some(Ok(lat)), None) => point(&[lng, lat]),
        _ => Err(Problem::bad("at is lng,lat.")),
    }
}

#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod signoff_tests;
