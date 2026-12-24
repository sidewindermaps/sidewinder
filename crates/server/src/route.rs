//! `POST /v1/route`: a trip through its stops, past its pass-by points and
//! the places worth seeing it asks for, on each leg's map.

use crate::admission::{JsonBytes, before_search, queue_started, run_within_limits_bytes};
use crate::cues::{Cue, Cues};
use crate::customizer::CustomizeAccess;
use crate::gates::Capability;
use crate::place_source::{AlongAsk, OpenFilter, PlaceFilter};
use crate::shape::{Attribution, GeometryFormat, Leg, RouteAnswer, ShapeOptions, ShapedMeta, shape_legs_full};
use crate::{
    App, Avoid, DISCONNECTED_MAPS, Map, PassPlaces, Problem, QUEUE_WAIT, Waypoint, cues, gates, pass_by, pass_places, profiles, read_body, refs, stopped,
    street,
};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde_json::Value;
use sidewinder_core::alternatives::Config as AlternativesConfig;
use sidewinder_core::compare;
use sidewinder_core::cost::Metric;
use sidewinder_core::graph;
use sidewinder_core::plan;
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, SearchStopped, Snap};
use sidewinder_core::summary::SummaryLeg;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

pub(crate) const MAX_POINTS: usize = 30;

/// Maximum helper search workers borrowed for parallel multi-stop `/v1/route`
/// legs (4 threads total including the request's own worker, matching
/// `/v1/matrix` and `/v1/isochrone` to bound concurrent `Search` workspace
/// retention and keep per-request helper bursts fair under concurrent load).
const MAX_LEG_HELPERS: usize = 3;

/// Minimum remaining request work budget before borrowing helper threads for
/// parallel multi-stop legs, keeping tiny artificial test budgets sequential.
const PARALLEL_MIN_LEG_BUDGET: usize = 4096;

fn default_true() -> bool {
    true
}

/// Optional `alternatives` request setting on `POST /v1/route`.
/// Omitted or `false` disables alternatives; `true` or an options object
/// enables them. Explicit `null`, wrong types, unknown fields, and out-of-range
/// values are rejected with `400 bad_request`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Alternatives(Option<AlternativesConfig>);

impl Alternatives {
    pub fn config(&self) -> Option<AlternativesConfig> {
        self.0
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AlternativesObject {
    #[serde(default, deserialize_with = "optional_usize")]
    count: Option<usize>,
    #[serde(default, deserialize_with = "optional_f64")]
    max_extra_duration: Option<f64>,
    #[serde(default, deserialize_with = "optional_f64")]
    max_stretch: Option<f64>,
    #[serde(default, deserialize_with = "optional_f64")]
    max_overlap: Option<f64>,
}

fn optional_usize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

fn optional_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}

impl<'de> Deserialize<'de> for Alternatives {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct AltVisitor;
        impl<'de> Visitor<'de> for AltVisitor {
            type Value = Alternatives;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a boolean or an alternatives options object")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Alternatives, E> {
                Ok(Alternatives(v.then(AlternativesConfig::default)))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Alternatives, A::Error> {
                let obj = AlternativesObject::deserialize(MapAccessDeserializer::new(map))?;
                let defaults = AlternativesConfig::default();
                let cfg = AlternativesConfig {
                    count: obj.count.unwrap_or(defaults.count),
                    max_extra_duration: obj.max_extra_duration,
                    max_stretch: obj.max_stretch.unwrap_or(defaults.max_stretch),
                    max_overlap: obj.max_overlap.unwrap_or(defaults.max_overlap),
                };
                cfg.validate().map_err(A::Error::custom)?;
                Ok(Alternatives(Some(cfg)))
            }
        }
        d.deserialize_any(AltVisitor)
    }
}

/// A route (`POST /v1/route`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RouteBody {
    /// Request up to 3 distinct alternative routes (`false` or omitted for none).
    #[serde(default)]
    pub alternatives: Alternatives,
    #[serde(default)]
    pub park_names: bool,
    #[serde(default)]
    pub ramp_crossings: bool,
    /// Output geometry format: `"geojson"` (default), `"polyline"`, or `"polyline6"`.
    #[serde(default)]
    pub geometry: GeometryFormat,
    /// Include turn-by-turn steps (default `true`).
    #[serde(default = "default_true")]
    pub steps: bool,
    /// Include street-class and traffic spans (default `true`).
    #[serde(default = "default_true")]
    pub classes: bool,
    /// Include bike infrastructure spans (default `true`).
    #[serde(default = "default_true")]
    pub infra: bool,
    /// Include busy crossings and turns across busy traffic (default `true`).
    #[serde(default = "default_true")]
    pub crossings: bool,
    /// Include standardized measured route summary (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    /// Include opt-in cost-model breakdown `explanation` (default `false`).
    #[serde(default)]
    pub explain: bool,
    /// Populate `summary.character.highlights[].places` from the mounted place source (default `false`).
    #[serde(default)]
    pub character_places: bool,
    /// Optional local wall-clock departure time (`YYYY-MM-DDTHH:MM[:SS]`, no UTC `Z` or offset)
    /// for `.char` time-of-day activity modulation and `characterPlaces` opening-hours filtering.
    #[serde(default, deserialize_with = "crate::tradeoffs::optional_some")]
    pub at: Option<String>,
    /// [lng, lat] each, a stop (anything after the first two numbers is
    /// ignored); or an object, a stop or a pass-by point (`pass_by`).
    pub waypoints: Vec<Waypoint>,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// Places worth seeing, passed on the way (`pass_places`).
    #[serde(default)]
    pub pass_places: Option<PassPlaces>,
    /// What the turn steps say beside a direction (`cues`).
    #[serde(default)]
    pub cues: Vec<Cue>,
    /// Trade-off objective when paired with `budget` (`comfort`, `scenic`, `vibrant`, `indie`,
    /// `nightlife`, `food`, `culture`, `green`, `waterfront`, `quiet`, `flat` for bike/walk;
    /// `no-highways`, `fewer-turns`, `flat` for car).
    #[serde(default, deserialize_with = "crate::tradeoffs::optional_some")]
    pub optimize: Option<sidewinder_core::tradeoffs::Objective>,
    /// Optional duration-budget constraint returning the highest-objective non-dominated route within budget.
    #[serde(default, deserialize_with = "crate::tradeoffs::optional_some")]
    pub budget: Option<crate::tradeoffs::BudgetRequest>,
    /// The street choice, resolved (`street::read`).
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
    /// True when the caller explicitly supplied `profile` in the request JSON.
    #[serde(skip)]
    pub explicit_profile: bool,
    /// Whether a long leg may ask the region's customizer for its profile's
    /// own weights, and under which isolation class; never
    /// read from a request's JSON.
    #[serde(skip)]
    pub customize: CustomizeAccess,
    /// Opt-in `.tt` auto-promotion access (`Off` when `--customize-tt-auto-hits`
    /// and `--customize-tt-public-auto-hits` are both `0`, the default).
    #[serde(skip)]
    pub customize_tt: CustomizeAccess,
}

impl crate::street::Request for RouteBody {
    const ENDPOINT: crate::street::Endpoint = crate::street::Endpoint::Route;
    fn resolved(&mut self, street: sidewinder_core::preferences::Resolved) {
        self.street = Some(street);
    }
    fn set_explicit_profile(&mut self, explicit: bool) {
        self.explicit_profile = explicit;
    }
}

impl RouteBody {
    /// The street choice, resolved.
    pub fn street(&self) -> &sidewinder_core::preferences::Resolved {
        crate::street::of(&self.street)
    }
}

pub(crate) fn character_highlight_filter(themes: &[String]) -> PlaceFilter {
    let only_vibrant = themes.len() == 1 && themes[0] == "vibrant";
    let mut tags: Vec<String> = Vec::new();
    let mut push = |t: &str| {
        if !tags.iter().any(|existing| existing == t) {
            tags.push(t.to_string());
        }
    };
    let mut has_custom = false;
    for theme in themes {
        match theme.as_str() {
            "food" => push("food_and_drink"),
            "nightlife" => push("nightlife"),
            "culture" => {
                push("arts_and_culture");
                push("sight");
            }
            "indie" => {
                push("shopping");
                push("food_and_drink");
                push("arts_and_culture");
            }
            "waterfront" => {
                push("sight");
                push("food_and_drink");
                push("arts_and_culture");
            }
            "vibrant" => {}
            _ => {
                has_custom = true;
            }
        }
    }
    if has_custom {
        tags.clear();
    }
    PlaceFilter {
        tags,
        exclude_tags: if only_vibrant { Vec::new() } else { vec!["chain".into()] },
        ..PlaceFilter::default()
    }
}

fn validate_alternatives_request(body: &RouteBody) -> Result<(), Problem> {
    if body.alternatives.config().is_none() {
        return Ok(());
    }
    if body.budget.is_some() || body.optimize.is_some() {
        return Err(Problem::bad("alternatives cannot be combined with budget."));
    }
    if body.pass_places.is_some() {
        return Err(Problem::bad("alternatives cannot be combined with passPlaces."));
    }
    if body.waypoints.iter().any(|w| matches!(w, Waypoint::Object(o) if o.pass)) {
        return Err(Problem::bad("alternatives cannot be combined with pass-by waypoints."));
    }
    if body.waypoints.len() != 2 {
        return Err(Problem::bad("alternatives requires exactly 2 waypoints (origin and destination)."));
    }
    Ok(())
}

fn snap_same(a: &Snap, b: &Snap) -> bool {
    a.edge == b.edge
        && a.frac.to_bits() == b.frac.to_bits()
        && a.seg == b.seg
        && a.dir == b.dir
        && a.point[0].to_bits() == b.point[0].to_bits()
        && a.point[1].to_bits() == b.point[1].to_bits()
        && a.dist_m.to_bits() == b.dist_m.to_bits()
        && a.original.map(|p| [p[0].to_bits(), p[1].to_bits()]) == b.original.map(|p| [p[0].to_bits(), p[1].to_bits()])
}

/// Sets every per-slot abort flag on unwind (panic) so `std::thread::scope`
/// does not stall waiting for sibling workers to finish.
struct AbortAllOnDrop<'a> {
    aborts: &'a [Arc<AtomicBool>],
    armed: bool,
}

impl Drop for AbortAllOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            for abort in self.aborts {
                abort.store(true, Ordering::Release);
            }
        }
    }
}

struct LegOutcome {
    found: Result<(Route, Arc<Metric<'static>>, Vec<pass_by::Outcome>), Problem>,
    leg_control: SearchControl,
    leg_metric: Arc<Metric<'static>>,
    first: usize,
    detour_limit_m: Option<f64>,
    ends: (Snap, Snap),
    relocated_b: bool,
    was_preparing: bool,
}

fn notify_customizer(customize: CustomizeAccess, map: &Map, p: &sidewinder_core::cost::Params, public_hit_recorded: &mut Vec<*const Map>) {
    match customize {
        CustomizeAccess::Off => {}
        CustomizeAccess::Internal => {
            map.prepare(p);
        }
        CustomizeAccess::Public => {
            let ptr = map as *const Map;
            if !public_hit_recorded.contains(&ptr) {
                public_hit_recorded.push(ptr);
                map.record_public_hit(p);
            }
        }
    }
}

/// Maximum wall-clock budget spent enriching `summary.character.highlights[].places`
/// across primary and alternative routes in a single request.
const CHARACTER_PLACES_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
/// Maximum total `PlaceSource::along` calls across all highlights (primary + alternatives).
const MAX_CHARACTER_PLACE_QUERIES: usize = 12;
/// Maximum vertices passed to `PlaceSource::along` per highlight polyline.
const MAX_CHARACTER_HIGHLIGHT_VERTS: usize = 256;
/// RDP tolerance (metres) used to simplify raw highlight polylines before `PlaceSource::along`.
const CHARACTER_HIGHLIGHT_SIMPLIFY_M: f64 = 5.0;

/// Shared wall-clock and query-count budget for `characterPlaces` enrichment
/// across a route and its alternatives.
pub(crate) struct CharacterPlacesBudget {
    deadline: Instant,
    remaining_queries: usize,
}

impl CharacterPlacesBudget {
    pub(crate) fn new() -> Self {
        Self::with_limits(CHARACTER_PLACES_BUDGET, MAX_CHARACTER_PLACE_QUERIES)
    }

    pub(crate) fn with_limits(budget: std::time::Duration, max_queries: usize) -> Self {
        Self {
            deadline: Instant::now() + budget,
            remaining_queries: max_queries,
        }
    }
}

/// Simplifies a raw highlight polyline with Ramer-Douglas-Peucker at `tol_m`
/// metres and enforces an upper bound of `max_verts` vertices (preserving ends)
/// so `PlaceSource::along` never scans thousands of unsimplified vertices.
fn simplify_highlight_line(pts: &[[f64; 2]], tol_m: f64, max_verts: usize) -> Vec<[f64; 2]> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let rdp = |tol: f64| -> Vec<[f64; 2]> {
        let mut keep = vec![false; pts.len()];
        keep[0] = true;
        keep[pts.len() - 1] = true;
        let mut stack = vec![(0usize, pts.len() - 1)];
        let tol2 = tol * tol;
        while let Some((a, b)) = stack.pop() {
            if b <= a + 1 {
                continue;
            }
            let kx = pts[a][1].to_radians().cos().abs().max(1e-6) * 111_320.0;
            let ky = 110_540.0;
            let bx = sidewinder_core::geo::longitude_delta(pts[a][0], pts[b][0]) * kx;
            let by = (pts[b][1] - pts[a][1]) * ky;
            let l2 = bx * bx + by * by;
            let (mut far, mut far_d2) = (a, 0.0);
            for (i, p) in pts.iter().enumerate().take(b).skip(a + 1) {
                let px = sidewinder_core::geo::longitude_delta(pts[a][0], p[0]) * kx;
                let py = (p[1] - pts[a][1]) * ky;
                let t = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
                let dx = px - t * bx;
                let dy = py - t * by;
                let d2 = dx * dx + dy * dy;
                if d2 > far_d2 {
                    far = i;
                    far_d2 = d2;
                }
            }
            if far_d2 > tol2 {
                keep[far] = true;
                stack.push((a, far));
                stack.push((far, b));
            }
        }
        pts.iter().enumerate().filter(|&(i, _)| keep[i]).map(|(_, &p)| p).collect()
    };

    let mut tol = tol_m;
    let mut out = rdp(tol);
    for _ in 0..5 {
        if out.len() <= max_verts {
            return out;
        }
        tol *= 2.0;
        out = rdp(tol);
    }
    if out.len() > max_verts && max_verts >= 2 {
        let last = out.len() - 1;
        let mut sub = Vec::with_capacity(max_verts);
        for k in 0..max_verts {
            let idx = if k + 1 == max_verts { last } else { (k * last) / (max_verts - 1) };
            sub.push(out[idx]);
        }
        return sub;
    }
    out
}

impl App {
    /// Populates `summary.character.highlights[].places` from the mounted
    /// `PlaceSource`, simplifying highlight polylines, enforcing a shared
    /// wall-clock and query-count budget, honoring `control` cancellation, and
    /// deduplicating places across highlights.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_character_places(
        &self,
        answer: &mut RouteAnswer<'_>,
        highlight_lines: &[Vec<[f64; 2]>],
        meta: &mut ShapedMeta<'_>,
        attribution: &mut Attribution,
        open_at: Option<&str>,
        open_filter: Option<OpenFilter>,
        control: &SearchControl,
        budget: &mut CharacterPlacesBudget,
    ) {
        let Some(source) = &self.place_source else { return };
        let Some(highlights) = answer.summary.as_mut().and_then(|s| s.character.as_mut()).map(|c| c.highlights.as_mut_slice()) else {
            return;
        };
        if highlights.is_empty() || highlight_lines.is_empty() {
            return;
        }
        let mut seen_ids: Vec<String> = Vec::new();
        for (h, sub) in highlights.iter_mut().zip(highlight_lines) {
            if control.is_cancelled() || control.stop(0).is_some() || budget.remaining_queries == 0 || Instant::now() >= budget.deadline {
                break;
            }
            if sub.is_empty() {
                continue;
            }
            budget.remaining_queries -= 1;
            let simplified = simplify_highlight_line(sub, CHARACTER_HIGHLIGHT_SIMPLIFY_M, MAX_CHARACTER_HIGHLIGHT_VERTS);
            let filter = character_highlight_filter(&h.themes);
            let ask = AlongAsk {
                corridor: 35.0,
                limit: 3,
                filter: &filter,
                exclude: &seen_ids,
                only: None,
                open_at,
                open_filter,
            };
            let along = match source.along(&simplified, &ask) {
                Ok(Some(a)) => a,
                Ok(None) => continue,
                Err(_) => break,
            };
            let stamps = meta.places.get_or_insert_with(Vec::new);
            if !stamps.contains(&along.stamp) {
                stamps.push(along.stamp);
            }
            let found = match along.found {
                Ok(f) => f,
                Err(_) => break,
            };
            let mut sources = 0u64;
            let mut rows = Vec::with_capacity(3);
            for place in found.places {
                if seen_ids.iter().any(|id| id == &place.id) {
                    continue;
                }
                seen_ids.push(place.id);
                sources |= place.sources;
                rows.push(place.row);
                if rows.len() == 3 {
                    break;
                }
            }
            if rows.is_empty() {
                continue;
            }
            if sources != 0 {
                attribution.merge(&(found.credits)(sources));
            }
            h.places = Some(rows);
        }
    }

    /// POST /v1/route.
    pub fn route(&self, body: &RouteBody) -> Result<Value, Problem> {
        self.route_controlled(body, &SearchControl::request())
    }

    pub(crate) fn route_controlled(&self, body: &RouteBody, control: &SearchControl) -> Result<Value, Problem> {
        self.route_with_cost(body, control).map(|(answer, _)| answer)
    }

    pub(crate) fn route_with_cost(&self, body: &RouteBody, control: &SearchControl) -> Result<(Value, f64), Problem> {
        self.route_run(body, control, None, None, |answer, cost| {
            Ok((serde_json::to_value(answer).expect("route answer"), cost))
        })
    }

    /// Hot HTTP `/v1/route` path: builds the typed `RouteAnswer` and serializes
    /// directly into JSON bytes without constructing a `serde_json::Value` DOM.
    pub(crate) fn route_bytes(
        &self,
        body: &RouteBody,
        control: &SearchControl,
        refs: Option<&refs::Refs>,
        street: &sidewinder_core::preferences::Resolved,
    ) -> Result<JsonBytes, Problem> {
        self.route_run(body, control, refs, Some(street), |answer, _| {
            let bytes = answer
                .to_json_bytes()
                .map_err(|_| Problem::new(500, "internal", "Couldn't get a route. Try again in a moment."))?;
            Ok(JsonBytes {
                bytes,
                distance: Some(answer.distance),
                work: answer.meta.as_ref().and_then(|m| m.work),
            })
        })
    }

    fn route_run<T>(
        &self,
        body: &RouteBody,
        control: &SearchControl,
        refs: Option<&refs::Refs>,
        street: Option<&sidewinder_core::preferences::Resolved>,
        finish: impl FnOnce(&RouteAnswer<'_>, f64) -> Result<T, Problem>,
    ) -> Result<T, Problem> {
        if body.budget.is_some() || body.optimize.is_some() {
            return self.route_budget_run(body, control, refs, street.is_some(), finish);
        }
        let started = Instant::now();
        // The stops make the legs; pass-by points ride on them.
        let pass_by::ReadWaypoints {
            stops: points,
            headings,
            passes: mut pass_bys,
        } = pass_by::read(&body.waypoints, MAX_POINTS)?;
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let tod_weights = street::parse_at_param(body.at.as_deref(), p.is_car())?;
        // Places worth seeing: checked before anything is searched.
        let pass_places = match &body.pass_places {
            Some(ask) => {
                pass_places::refuse(p.is_car(), &pass_bys)?;
                Some(ask.check(p.foot)?)
            }
            None => None,
        };
        pass_by::refuse_drive(&pass_bys, p.is_car())?;
        let cues = Cues::of(&body.cues);
        cues::refuse(p.is_car(), cues)?;
        if !body.steps && !body.cues.is_empty() {
            return Err(Problem::bad("cues requires steps: true."));
        }
        if !body.crossings && body.ramp_crossings {
            return Err(Problem::bad("rampCrossings requires crossings: true."));
        }
        if body.character_places {
            if p.is_car() {
                return Err(Problem::bad("characterPlaces is for trips by bike and on foot."));
            }
            if !body.summary {
                return Err(Problem::bad("characterPlaces requires summary: true."));
            }
        }
        validate_alternatives_request(body)?;
        // A pass-by point sent with a place is passed at its outline's
        // edge, where the places index has one.
        if let Some(source) = &self.place_source {
            for pb in pass_bys.iter_mut() {
                if let Some(asked) = &pb.place
                    && let Some((point, polygons)) = source.outline(pb.point, asked)
                {
                    pb.outline = pass_places::Outline::new(point, polygons).map(Arc::new);
                }
            }
        }
        // A drive: only on maps with car facts, and no leg over 100 km in
        // a straight line unless its map's hierarchy serves the car. Both
        // before snapping; a far leg off every map is too far, as it was
        // before the cap could lift.
        let far = |i: usize| p.is_car() && plan::car_leg_too_far(points[i], points[i + 1]);
        let plan = match self.plan(&points) {
            Err(_) if (0..points.len() - 1).any(far) => {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            plan => plan?,
        };
        if (0..points.len() - 1).any(|i| far(i) && !plan[i].drives_far(&p)) {
            return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
        }
        if p.is_car() && plan.iter().any(|map| map.g.car_ways.is_empty()) {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        street::validate_character_on_maps(&body.street().custom_char, &plan)?;
        // Apply `at` time-of-day weights ONLY when `p` uses urban character channels
        // and at least one consulted map carries `.char` `tod_periods`, so non-character
        // and pure-waterfront profiles keep `.tt` turn-table hits intact.
        street::apply_tod_weights_for_maps(&mut p, tod_weights, &plan);
        // Ephemeral 15-minute `at` buckets must never enqueue background `.w`/`.tt` customizer jobs.
        let effective_customize = if p.char_tod_weights.is_some() { CustomizeAccess::Off } else { body.customize };
        let effective_customize_tt = if p.char_tod_weights.is_some() {
            CustomizeAccess::Off
        } else {
            body.customize_tt
        };
        // A drive's legs share one allowance (`car::REQUEST_WORK`, capped by
        // any tighter caller budget); other trips give each leg its own.
        let drive = p
            .is_car()
            .then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        // Resolve once on each searched map, even when several legs use it.
        let mut resolved = HashMap::new();
        for &map in &plan {
            let key = map as *const Map as usize;
            if let std::collections::hash_map::Entry::Vacant(slot) = resolved.entry(key) {
                slot.insert(body.avoid.resolve_for_route_controlled(map, &p, control)?);
            }
        }
        let resolved: Vec<_> = plan.iter().map(|&map| &resolved[&(map as *const Map as usize)]).collect();
        let metrics: Vec<_> = resolved.iter().map(|r| r.metric.clone()).collect();
        // Each leg's ends, snapped on its map: a stop where the trip changes
        // map is snapped on both.
        let mut ends: Vec<(Snap, Snap)> = Vec::with_capacity(plan.len());
        for (i, w) in points.windows(2).enumerate() {
            let (map, m) = (plan[i], &metrics[i]);
            let a = match ends.last() {
                Some(&(_, b)) if std::ptr::eq(plan[i - 1], map) => b,
                _ => map.snap_point_heading(m, w[0], headings[i])?,
            };
            if let Some(&(_, previous)) = ends.last()
                && !std::ptr::eq(plan[i - 1].g, map.g)
                && graph::haversine(previous.point, a.point) > 50.0
            {
                return Err(Problem::new(422, "disconnected_maps", DISCONNECTED_MAPS));
            }
            ends.push((a, map.snap_point_heading(m, w[1], headings[i + 1])?));
        }
        let mut leg_controls = Vec::with_capacity(plan.len());
        let mut leg_metrics = Vec::with_capacity(plan.len());
        let mut detour_limits: Vec<Option<f64>> = Vec::with_capacity(plan.len());
        let mut searched = Vec::with_capacity(plan.len());
        // At most one public hit per request per map, so multi-leg routes or
        // legs that are both wide and costly cannot amplify hit counts.
        let mut public_hit_recorded: Vec<*const Map> = Vec::new();
        if effective_customize_tt != CustomizeAccess::Off {
            let origin = match effective_customize_tt {
                CustomizeAccess::Internal => crate::customizer::Origin::Internal,
                CustomizeAccess::Public => crate::customizer::Origin::Public,
                CustomizeAccess::Off => unreachable!(),
            };
            let mut tt_hit_recorded: Vec<*const Map> = Vec::new();
            for &map in &plan {
                let ptr = map as *const Map;
                if !tt_hit_recorded.contains(&ptr) {
                    tt_hit_recorded.push(ptr);
                    map.record_tt_auto_hit(&p, origin);
                }
            }
        }
        let run_single_leg = |i: usize, ends_i: (Snap, Snap), mut leg: SearchControl, abort: Option<Arc<AtomicBool>>| -> LegOutcome {
            let (map, m) = (plan[i], &metrics[i]);
            let (a, b) = ends_i;
            let was_preparing = profiles::preparing_leg(map, &m.p, a.point, b.point);
            if was_preparing {
                leg.max_settled = leg.max_settled.max(profiles::PREPARING_SETTLED);
            }
            let search_ctrl = match abort {
                Some(flag) => leg.with_abort(flag),
                None => leg.clone(),
            };
            let passing: Vec<&pass_by::PassBy> = pass_bys.iter().filter(|x| x.leg == i).collect();
            let search = |a: &Snap, b: &Snap| {
                let leg_metric = map.leg_metric(m, a, b);
                let (found, first, detour_limit_m) = if passing.is_empty() {
                    let (found, ladder) = map.search_capped_with(&leg_metric, a, b, &search_ctrl, None, usize::MAX);
                    (found.map(|(r, m)| (r, m, Vec::new())), ladder.first, ladder.detour_limit_m)
                } else {
                    let (found, first) = map.search_passing_counted(&leg_metric, a, b, &search_ctrl, &passing, pass_by::PASS_WORK);
                    (found, first, None)
                };
                (found, leg_metric, first, detour_limit_m)
            };
            let (mut found, mut leg_metric, mut first, mut detour_limit_m) = search(&a, &b);
            let mut final_ends = (a, b);
            let mut relocated_b = false;
            // An end shut in a small piece of the map: moved to the
            // nearest street off it, within 500 m, and searched again. A
            // stop the leg before ended at stays where it ended.
            if matches!(&found, Err(e) if e.code == "no_route") && !m.is_car() && !search_ctrl.is_cancelled() {
                let move_a = i == 0 || !std::ptr::eq(plan[i - 1], map);
                let opened = map.opened(m);
                if let Some((na, nb)) =
                    map.snapper
                        .off_islands_with_heading(map.g, opened.as_ref().unwrap_or(m), &leg_metric, &a, &b, move_a, headings[i], headings[i + 1])
                    && !search_ctrl.is_cancelled()
                    && let (again @ Ok(_), again_metric, again_first, again_limit) = search(&na, &nb)
                {
                    (found, leg_metric, detour_limit_m) = (again, again_metric, again_limit);
                    first = first.max(again_first);
                    final_ends = (na, nb);
                    relocated_b = !snap_same(&nb, &b);
                }
            }
            LegOutcome {
                found,
                leg_control: leg,
                leg_metric,
                first,
                detour_limit_m,
                ends: final_ends,
                relocated_b,
                was_preparing,
            }
        };

        // Keep car trips (`drive.is_some()`) sequential because all car legs
        // share one `car::REQUEST_WORK` allowance; running them concurrently
        // could race non-deterministically near the 16M exhaustion cliff.
        // For non-car trips, each leg has its own `for_leg()` budget; skip
        // helper borrowing on short 2–3 leg routes where every leg is a direct
        // Turn-Table CCH hit (~1–3 ms sequentially).
        let all_fast_tt = plan.len() < 4
            && pass_bys.is_empty()
            && headings.iter().all(Option::is_none)
            && (0..plan.len()).all(|i| {
                sidewinder_core::hierarchy::turn_table::metric_eligible(&metrics[i]).is_some()
                    && (!plan[i].rider_ends || sidewinder_core::rider_ends::View::for_leg(&metrics[i], ends[i].0.edge, ends[i].1.edge).is_none())
            });
        let helpers = if plan.len() >= 2
            && drive.is_none()
            && !all_fast_tt
            && !control.is_cancelled()
            && control.abort.is_none()
            && control.work.remaining() >= PARALLEL_MIN_LEG_BUDGET
            && self.admission.workers() > 1
        {
            let want = (plan.len() - 1).min(MAX_LEG_HELPERS).min(self.admission.workers().saturating_sub(1));
            self.admission.try_helpers(want)
        } else {
            Vec::new()
        };

        if helpers.is_empty() {
            for i in 0..plan.len() {
                let (map, m) = (plan[i], &metrics[i]);
                let outcome = run_single_leg(i, ends[i], control.leg_of(drive.as_ref()), None);
                if outcome.was_preparing {
                    // Its own weights, made in the background where the
                    // region's customizer is on and the key may ask; this
                    // leg goes on as it is.
                    notify_customizer(effective_customize, map, &m.p, &mut public_hit_recorded);
                }
                ends[i] = outcome.ends;
                if outcome.relocated_b && i + 1 < plan.len() && std::ptr::eq(plan[i + 1], map) {
                    ends[i + 1].0 = ends[i].1;
                }
                // A costly leg asks for its profile's own weights afterwards,
                // so the next one like it is searched exactly; this one has its
                // answer already, or ran out, or its client went away. Costly by
                // its first search, the one its own weights speed up.
                if effective_customize != CustomizeAccess::Off && profiles::costly_leg(map, &m.p, ends[i].0.point, ends[i].1.point, outcome.first) {
                    notify_customizer(effective_customize, map, &m.p, &mut public_hit_recorded);
                }
                profiles::log_long_leg(map, &m.p, ends[i].0.point, ends[i].1.point, outcome.first);
                searched.push(outcome.found?);
                leg_controls.push(outcome.leg_control);
                leg_metrics.push(outcome.leg_metric);
                detour_limits.push(outcome.detour_limit_m);
            }
        } else {
            // Per-leg abort flags + `earliest_fail` guarantee deterministic
            // lowest-index error reporting: a failing leg `i` cancels all later
            // legs `j > i` immediately without disturbing any earlier leg `k < i`.
            let n_legs = plan.len();
            let aborts: Vec<Arc<AtomicBool>> = (0..n_legs).map(|_| Arc::new(AtomicBool::new(false))).collect();
            let earliest_fail = AtomicUsize::new(usize::MAX);
            let next = AtomicUsize::new(0);
            let slots: Vec<Mutex<Option<LegOutcome>>> = (0..n_legs).map(|_| Mutex::new(None)).collect();

            let run_worker = || {
                let mut panic_guard = AbortAllOnDrop { aborts: &aborts, armed: true };
                loop {
                    if control.is_cancelled() {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n_legs || i >= earliest_fail.load(Ordering::Acquire) || aborts[i].load(Ordering::Acquire) {
                        break;
                    }
                    let outcome = run_single_leg(i, ends[i], control.for_leg(), Some(aborts[i].clone()));
                    if outcome.found.is_err() && !control.is_cancelled() && !aborts[i].load(Ordering::Acquire) {
                        earliest_fail.fetch_min(i, Ordering::AcqRel);
                        for abort in &aborts[i + 1..] {
                            abort.store(true, Ordering::Release);
                        }
                    }
                    *slots[i].lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
                }
                panic_guard.armed = false;
            };

            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(helpers.len());
                for permit in helpers {
                    handles.push(s.spawn(move || {
                        let _permit = permit;
                        run_worker();
                    }));
                }
                run_worker();
                for h in handles {
                    if let Err(panic) = h.join() {
                        std::panic::resume_unwind(panic);
                    }
                }
            });

            // Reduce legs in strict ascending order `0..n_legs`:
            // - Re-run leg `i` sequentially if leg `i - 1` relocated its
            //   destination on the same map (cascading seamlessly), or if an
            //   earlier leg's stale pre-relocation failure aborted/skipped `i`.
            // - Run customizer notifications and long-leg logs in exact order
            //   up to any lowest-index failing leg.
            let mut need_rerun = false;
            for (i, slot) in slots.into_iter().enumerate() {
                let (map, m) = (plan[i], &metrics[i]);
                let parallel = slot.into_inner().unwrap_or_else(PoisonError::into_inner);
                let outcome = if !need_rerun
                    && !aborts[i].load(Ordering::Acquire)
                    && let Some(outcome) = parallel
                {
                    outcome
                } else if control.is_cancelled() {
                    return Err(stopped(SearchStopped::Cancelled));
                } else {
                    run_single_leg(i, ends[i], control.for_leg(), None)
                };
                if outcome.was_preparing {
                    notify_customizer(effective_customize, map, &m.p, &mut public_hit_recorded);
                }
                ends[i] = outcome.ends;
                if effective_customize != CustomizeAccess::Off && profiles::costly_leg(map, &m.p, ends[i].0.point, ends[i].1.point, outcome.first) {
                    notify_customizer(effective_customize, map, &m.p, &mut public_hit_recorded);
                }
                profiles::log_long_leg(map, &m.p, ends[i].0.point, ends[i].1.point, outcome.first);
                let found = outcome.found?;
                if outcome.relocated_b && i + 1 < n_legs && std::ptr::eq(plan[i + 1], map) {
                    ends[i + 1].0 = ends[i].1;
                    need_rerun = true;
                } else {
                    need_rerun = false;
                }
                searched.push(found);
                leg_controls.push(outcome.leg_control);
                leg_metrics.push(outcome.leg_metric);
                detour_limits.push(outcome.detour_limit_m);
            }
        }
        let mut routes = Vec::with_capacity(searched.len());
        let mut metrics: Vec<Arc<Metric<'static>>> = Vec::with_capacity(searched.len());
        let mut outcomes = Vec::with_capacity(searched.len());
        for (r, m, o) in searched {
            routes.push(r);
            metrics.push(m);
            outcomes.push(o);
        }
        let mut settled: usize = routes.iter().map(|r| r.settled).sum();
        // Places worth seeing: the plain route above, then the route
        // past the places picked along it, where one passes the checks.
        let passed_places = match &pass_places {
            None => None,
            Some(ask) => {
                let plain: Vec<(Route, Arc<Metric<'static>>)> = routes.iter().cloned().zip(metrics.iter().cloned()).collect();
                let trip = pass_places::Trip {
                    p: &p,
                    plan: &plan,
                    metrics: &leg_metrics,
                    controls: &leg_controls,
                    ends: &ends,
                    stops: &points,
                    ramp_crossings: body.ramp_crossings,
                    work: pass_by::PASS_WORK,
                };
                let mut outcome = self.pass_places(ask, &trip, &plain)?;
                settled += outcome.work;
                if let Some(legs) = outcome.legs.take() {
                    routes.clear();
                    metrics.clear();
                    for (r, m) in legs {
                        routes.push(r);
                        metrics.push(m);
                    }
                }
                Some((ask.clone(), outcome))
            }
        };
        let legs: Vec<Leg> = plan
            .iter()
            .zip(&metrics)
            .zip(&routes)
            .map(|((map, m), route)| Leg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route,
            })
            .collect();
        let opts = ShapeOptions {
            geometry: body.geometry,
            steps: body.steps,
            classes: body.classes,
            infra: body.infra,
            crossings: body.crossings,
            summary: body.summary,
            explain: body.explain,
            character_places: body.character_places,
            ramp_crossings: body.ramp_crossings,
            park_names: body.park_names,
            cues,
        };
        let mut attribution = Attribution::Static(crate::elevation_attribution_ref(&plan));
        let alt_routes: Vec<Route>;
        let mut answer = if let Some(alt_cfg) = body.alternatives.config() {
            let map = plan[0];
            let m = &metrics[0];
            let (a, b) = ends[0];
            let alt_res = map.find_alternatives(m, &leg_metrics[0].p, detour_limits[0], &a, &b, &routes[0], alt_cfg, &leg_controls[0])?;
            settled += alt_res.settled;
            alt_routes = alt_res.routes;

            let primary_sum_leg = [SummaryLeg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route: &routes[0],
            }];
            let mut primary_pins: Vec<usize> = Vec::new();
            let mut alt_pins: Vec<Vec<usize>> = Vec::with_capacity(alt_routes.len());
            for alt in &alt_routes {
                let alt_sum_leg = [SummaryLeg {
                    g: map.g,
                    m: m.as_ref(),
                    crossings: &map.crossings,
                    route: alt,
                }];
                let (pp, ap) = compare::divergence_pin_indices(&primary_sum_leg, &alt_sum_leg);
                primary_pins.extend(pp);
                alt_pins.push(ap);
            }
            primary_pins.sort_unstable();
            primary_pins.dedup();
            for pins in &mut alt_pins {
                pins.sort_unstable();
                pins.dedup();
            }

            let mut primary_full = shape_legs_full(&p, &legs, opts, true, &primary_pins, false, |_, _, _| {});
            let primary_summary = primary_full.summary.as_ref().expect("always_compute_summary is true");

            let mut meta = self.meta_typed(started, Some(settled), &plan);
            if routes.iter().any(|r| r.cap_skipped) {
                meta.detour_cap_skipped = Some(true);
            }
            let mut char_places_budget = CharacterPlacesBudget::new();
            if cues.landmark {
                if control.is_cancelled() {
                    return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
                }
                let lm = self.landmarks_typed(
                    &primary_full.line,
                    primary_full.answer.steps.as_deref_mut().unwrap_or(&mut []),
                    &primary_full.corners,
                );
                lm.apply(&mut meta, &mut attribution);
            }
            if body.character_places {
                let at_open_filter = body.at.as_ref().map(|_| OpenFilter::OpenOrUnknown);
                self.attach_character_places(
                    &mut primary_full.answer,
                    &primary_full.character_highlight_lines,
                    &mut meta,
                    &mut attribution,
                    body.at.as_deref(),
                    at_open_filter,
                    control,
                    &mut char_places_budget,
                );
            }

            let mut shaped_alts = Vec::with_capacity(alt_routes.len());
            for (alt, pins) in alt_routes.iter().zip(&alt_pins) {
                let alt_leg = [Leg {
                    g: map.g,
                    m: m.as_ref(),
                    crossings: &map.crossings,
                    route: alt,
                }];
                let alt_sum_leg = [SummaryLeg {
                    g: map.g,
                    m: m.as_ref(),
                    crossings: &map.crossings,
                    route: alt,
                }];
                let mut alt_full = shape_legs_full(&p, &alt_leg, opts, true, pins, false, |_, _, _| {});
                if cues.landmark {
                    if control.is_cancelled() {
                        return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
                    }
                    let lm = self.landmarks_typed(&alt_full.line, alt_full.answer.steps.as_deref_mut().unwrap_or(&mut []), &alt_full.corners);
                    lm.apply(&mut meta, &mut attribution);
                }
                if body.character_places {
                    let at_open_filter = body.at.as_ref().map(|_| OpenFilter::OpenOrUnknown);
                    self.attach_character_places(
                        &mut alt_full.answer,
                        &alt_full.character_highlight_lines,
                        &mut meta,
                        &mut attribution,
                        body.at.as_deref(),
                        at_open_filter,
                        control,
                        &mut char_places_budget,
                    );
                }
                let alt_summary = alt_full.summary.as_ref().expect("always_compute_summary is true");
                let mut comparison = compare::compare_legs_with_summaries(
                    &primary_sum_leg,
                    primary_summary,
                    primary_full.raw_crossings.as_deref(),
                    &alt_sum_leg,
                    alt_summary,
                    alt_full.raw_crossings.as_deref(),
                );
                comparison.remap_spans(&primary_full.at, &alt_full.at);
                alt_full.answer.avoid = body.avoid.response(&[(resolved[0], Some(alt))], true);
                shaped_alts.push(alt_full.answer.into_alternative(comparison));
            }

            primary_full.answer.alternatives = Some(shaped_alts);
            primary_full.answer.attribution = Some(attribution);
            primary_full.answer.meta = Some(meta);
            primary_full.answer
        } else {
            let mut full = shape_legs_full(&p, &legs, opts, false, &[], passed_places.is_some(), |answer, kept, line| {
                if !pass_bys.is_empty() {
                    answer.passes = Some(pass_by::answer(&pass_bys, &outcomes, &routes, kept));
                }
                if let Some((ask, outcome)) = &passed_places {
                    answer.pass_places = Some(outcome.answer_on(line, ask.within()));
                }
            });
            // Landmarks at the turns' corners: one read of the places along the line.
            if cues.landmark && control.is_cancelled() {
                return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
            }
            let landmarks = cues.landmark.then(|| {
                let steps = full.answer.steps.as_deref_mut().unwrap_or(&mut []);
                self.landmarks_typed(&full.line, steps, &full.corners)
            });
            let mut meta = self.meta_typed(started, Some(settled), &plan);
            if routes.iter().any(|r| r.cap_skipped) {
                // A leg's detour cap went unchecked or unmet for want of work.
                meta.detour_cap_skipped = Some(true);
            }
            if let Some((_, outcome)) = &passed_places {
                // The places index consulted, as places answers say it, and the
                // credits of the places named, each credit once (OpenStreetMap's,
                // in the one shape, is the map's already).
                meta.places = Some(outcome.snapshot.iter().cloned().collect());
                attribution.merge(&outcome.credits);
            }
            if let Some(landmarks) = landmarks {
                landmarks.apply(&mut meta, &mut attribution);
            }
            if body.character_places {
                let (open_at, open_filter) = match &passed_places {
                    Some((ask, _)) if ask.open_at().is_some() => (ask.open_at(), ask.open_filter()),
                    _ => (body.at.as_deref(), body.at.as_ref().map(|_| OpenFilter::OpenOrUnknown)),
                };
                let mut char_places_budget = CharacterPlacesBudget::new();
                self.attach_character_places(
                    &mut full.answer,
                    &full.character_highlight_lines,
                    &mut meta,
                    &mut attribution,
                    open_at,
                    open_filter,
                    control,
                    &mut char_places_budget,
                );
            }
            full.answer.attribution = Some(attribution);
            full.answer.meta = Some(meta);
            full.answer
        };
        answer.avoid = body
            .avoid
            .response(&resolved.iter().zip(&routes).map(|(r, route)| (*r, Some(route))).collect::<Vec<_>>(), true);
        if let Some(refs) = refs {
            refs.apply(&mut answer);
        }
        if let Some(street) = street {
            let regions: Vec<String> = answer
                .meta
                .as_ref()
                .and_then(|m| m.maps.as_ref())
                .into_iter()
                .flatten()
                .map(|m| m.region.to_string())
                .collect();
            answer.profile = Some(street::echo_for_params(self, street, &p, &regions));
        }
        let cost = routes.iter().map(|r| f64::from(r.weight)).sum();
        finish(&answer, cost)
    }
}

pub(crate) async fn route_handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (mut body, mut uses): (RouteBody, Vec<Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let budget_spec = match crate::tradeoffs::validate_route_budget(&body, app.walk_params.as_ref()) {
        Ok(b) => b,
        Err(p) => return crate::answer(Err(p)),
    };
    let street = budget_spec.as_ref().map(|s| s.echo_resolved().clone()).unwrap_or_else(|| body.street().clone());
    let car = street.mode == "car";
    if car {
        match gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    // The request gates (design 3.1): pass-by points, places passed, and a
    // long leg between two stops. Points the route can't read are its own
    // checks' to refuse.
    if body.waypoints.iter().any(|w| matches!(w, Waypoint::Object(o) if o.pass)) {
        uses.push(Capability::PASS_BY);
    }
    if body.pass_places.is_some() {
        uses.push(Capability::PASS_PLACES);
    }
    if app.place_source.is_some() && (body.character_places || Cues::of(&body.cues).landmark) && !uses.contains(&Capability::PLACES) {
        uses.push(Capability::PLACES);
    }
    if let Err(p) = validate_alternatives_request(&body) {
        return crate::answer(Err(p));
    }
    if let Err(p) = street::parse_at_param(body.at.as_deref(), car) {
        return crate::answer(Err(p));
    }
    // Stops given by ref (`refs`): what the ids need of the plan checked
    // first, so a key that can't look them up never does; then each made
    // the point its trip ends at, under the route's own model, before the
    // long-leg gate measures the legs.
    let refs = if refs::asked(&body.waypoints).next().is_some() {
        let what = street::log_line("route", &street, body.waypoints.len());
        let more = match app.ref_uses(&body.waypoints) {
            Ok(more) => more,
            Err(p) => return refs::refused(&what, p),
        };
        for c in more {
            if !uses.contains(&c) {
                uses.push(c);
            }
        }
        if let Err(r) = gates::check(&app, &grant, &uses) {
            return *r;
        }
        let mut p = street.params.clone();
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let looking = app.clone();
        let resolved = before_search(move || {
            let refs = looking.resolve_refs(&mut body.waypoints, &p);
            (body, refs)
        })
        .await;
        match resolved {
            Some((read, Ok(refs))) => {
                body = read;
                Some(refs)
            }
            Some((_, Err(p))) => return refs::refused(&what, p),
            None => return refs::refused(&what, refs::fault()),
        }
    } else {
        None
    };
    let stops: Vec<[f64; 2]> = body
        .waypoints
        .iter()
        .filter(|w| !matches!(w, Waypoint::Object(o) if o.pass))
        .filter_map(|w| crate::point(w.coords()).ok())
        .collect();
    if gates::long_leg(&stops, &street.params) {
        uses.push(Capability::LONG_TRIPS);
    }
    if let Err(r) = gates::check(&app, &grant, &uses) {
        return *r;
    }
    body.customize = crate::profiles::customize_access(&app, &grant);
    body.customize_tt = crate::profiles::customize_tt_auto_access(&app, &grant);
    let what = street::log_line("route", &street, body.waypoints.len());
    run_within_limits_bytes(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
        app.route_bytes(&body, control, refs.as_ref(), &street)
    })
    .await
}

#[cfg(test)]
mod island_tests;
#[cfg(test)]
mod private_street_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture_app;
    use serde_json::json;
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::search::{Fastest, Sampling, Search, SearchControl, SearchStopped, Tree, WorkBudget};
    use std::sync::Barrier;

    fn cap_app() -> App {
        let mut n = crate::support::shortcut_network(2000.0);
        let mut previous = 0;
        for k in 0..200 {
            let mut point = n.nodes[0];
            point[0] -= (k + 1) * 100;
            let next = n.nodes.len() as u32;
            n.nodes.push(point);
            n.flags.push(0);
            n.edge(previous, next);
            previous = next;
        }
        App::new(Box::leak(Box::new(n.build())))
    }

    fn cap_ends(app: &App) -> ([f64; 2], [f64; 2]) {
        let g = app.maps[0].g;
        (crate::support::at(g, 0, 0.5).point, crate::support::at(g, 2, 0.5).point)
    }

    #[test]
    fn alternatives_car_honors_single_shared_work_budget_and_cancellation() {
        let app = fixture_app();
        let (a, b) = ([-90.2640, 38.6095], [-90.2425, 38.6032]);
        let plain_body = crate::street::read(json!({
            "waypoints": [a, b],
            "mode": "car",
            "profile": "fastest"
        }))
        .unwrap();
        let plain = app.route(&plain_body).unwrap();
        let primary_work = plain["meta"]["work"].as_u64().unwrap() as usize;

        let alt_body = crate::street::read(json!({
            "waypoints": [a, b],
            "mode": "car",
            "profile": "fastest",
            "alternatives": {"count": 3, "maxStretch": 1.35, "maxOverlap": 0.75}
        }))
        .unwrap();
        let full = app.route(&alt_body).unwrap();
        let full_work = full["meta"]["work"].as_u64().unwrap() as usize;
        assert!(
            full_work > primary_work,
            "expected alternatives to spend work beyond primary: {full_work} vs {primary_work}"
        );

        // Budget tighter than primary fails cleanly with 422 search_exhausted and respects limit.
        let sub_primary = (primary_work / 2).max(1);
        let control_low = SearchControl {
            work: Arc::new(WorkBudget::new(sub_primary)),
            ..SearchControl::default()
        };
        let err = app.route_controlled(&alt_body, &control_low).unwrap_err();
        assert_eq!(err.code, "search_exhausted");
        assert!(control_low.work.used() <= sub_primary);

        // Budget allowing primary + part of alternatives succeeds cleanly without exceeding limit.
        let mid_limit = primary_work + ((full_work - primary_work) / 3).max(1);
        let control_mid = SearchControl {
            work: Arc::new(WorkBudget::new(mid_limit)),
            ..SearchControl::default()
        };
        let partial = app.route_controlled(&alt_body, &control_mid).unwrap();
        assert!(partial["alternatives"].is_array());
        assert!(
            control_mid.work.used() <= mid_limit,
            "shared car budget exceeded: used {} > limit {}",
            control_mid.work.used(),
            mid_limit
        );

        // Cancelled control returns 408 cancelled.
        let cancelled = SearchControl::default();
        cancelled.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let err = app.route_controlled(&alt_body, &cancelled).unwrap_err();
        assert_eq!(err.code, "cancelled");
    }

    #[test]
    fn route_work_budget_is_per_leg() {
        let app = fixture_app();
        let (a, b) = ([-90.259, 38.6076], [-90.254, 38.6076]);
        let leg = |points: Value| {
            app.route(&crate::street::read(json!({"waypoints":points,"profile":"direct"})).unwrap())
                .unwrap()
        };
        let counts: Vec<_> = [leg(json!([a, b])), leg(json!([b, a]))]
            .iter()
            .map(|r| r["meta"]["work"].as_u64().unwrap() as usize)
            .collect();
        let limit = *counts.iter().max().unwrap() + 1;
        assert!(counts.iter().all(|&n| n > limit / 2), "counts: {counts:?}");
        let control = SearchControl {
            work: Arc::new(WorkBudget::new(limit)),
            ..SearchControl::default()
        };
        let body = crate::street::read(json!({"waypoints":[a,b,a], "profile":"direct"})).unwrap();
        app.route_controlled(&body, &control).unwrap();
        assert_eq!(control.work.used(), counts.iter().sum::<usize>());
        assert!(control.work.used() > limit);
    }

    #[test]
    fn map_returns_routes_found_on_last_budget_unit() {
        let app = fixture_app();
        let map = &app.maps[0];
        let m = map.metric(&Params::builtin("direct", None).unwrap());
        let a = map.snap(&m, [-90.259, 38.6076]).unwrap();
        let b = map.snap(&m, [-90.25, 38.6076]).unwrap();
        for capped in [false, true] {
            let run = |control: &SearchControl| {
                if capped {
                    map.search_capped_controlled(&m, &a, &b, control).map(|r| r.0)
                } else {
                    map.search(&m, &a, &b, control)
                }
            };
            let control = SearchControl::request();
            run(&control).unwrap();
            let exact = SearchControl {
                work: Arc::new(WorkBudget::new(control.work.used())),
                ..SearchControl::default()
            };
            run(&exact).unwrap();
            assert!(exact.work.exhausted());
        }
    }

    #[test]
    fn all_search_endpoints_honor_the_request_budget() {
        let app = fixture_app();
        let (a, b) = ([-90.259, 38.6076], [-90.25, 38.6076]);
        for (endpoint, body) in [
            ("route", json!({"waypoints":[a,b]})),
            ("route_alternatives", json!({"waypoints":[a,b],"alternatives":true})),
            ("compare", json!({"waypoints":[a,b],"baseline":{},"candidate":{"profile":"direct"}})),
            ("tradeoffs", json!({"waypoints":[a,b],"optimize":"comfort"})),
            ("loop", json!({"from":a,"distance":2000})),
            ("sketch", json!({"line":[a,b]})),
            ("annotate", json!({"line":[a,b]})),
            ("annotate_repair", json!({"line":[a,b],"repair":true})),
            ("matrix", json!({"from":a,"to":[b]})),
            ("detours", json!({"from":a,"to":b,"stops":[b]})),
            ("isochrone", json!({"from":a,"bands":[60]})),
        ] {
            let control = SearchControl {
                work: Arc::new(WorkBudget::new(1)),
                ..SearchControl::default()
            };
            let result = match endpoint {
                "route" | "route_alternatives" => app.route_controlled(&crate::street::read(body).unwrap(), &control),
                "compare" => app.compare_controlled(&crate::compare::read(body).unwrap(), &control),
                "tradeoffs" => app.tradeoffs_controlled(&crate::tradeoffs::read(body).unwrap(), &control),
                "matrix" => app.matrix_controlled(&crate::street::read(body).unwrap(), &control),
                "detours" => app.detours_controlled(&crate::street::read(body).unwrap(), &control),
                "isochrone" => app.isochrone_controlled(&crate::street::read(body).unwrap(), &control),
                "loop" => app.loop_controlled(&crate::street::read(body).unwrap(), &control),
                "sketch" => app.sketch_controlled(&crate::street::read(body).unwrap(), &control),
                "annotate" | "annotate_repair" => app.annotate_controlled(&crate::street::read(body).unwrap(), &control),
                _ => unreachable!(),
            };
            let error = result.unwrap_err();
            assert_eq!(error.status, 422, "{endpoint}");
            assert_eq!(error.code, "search_exhausted", "{endpoint}");
            if endpoint == "loop" {
                assert!(control.work.used() >= 1);
            } else {
                assert_eq!(control.work.used(), 1, "{endpoint}");
            }
        }
    }

    #[test]
    fn failed_searches_and_isochrone_auxiliaries_charge_actual_work() {
        let app = fixture_app();
        let map = &app.maps[0];
        let m = map.metric(&Params::builtin("direct", None).unwrap());
        let src = map.snap(&m, [-90.259, 38.6076]).unwrap();
        let dst = map.snap(&m, [-90.25, 38.6076]).unwrap();
        let control = SearchControl {
            max_settled: 2,
            work: Arc::new(WorkBudget::new(5)),
            ..SearchControl::default()
        };
        let mut search = Search::new(map.g);
        search.control = control.clone();
        for expected in [2, 4, 5] {
            assert!(search.route(map.g, &m, &src, &dst).is_none());
            assert_eq!(control.work.used(), expected);
        }
        let control = SearchControl {
            work: Arc::new(WorkBudget::new(3)),
            ..SearchControl::default()
        };
        let fastest = Fastest::new(map.g, &m, &src, 3600.0, &control);
        assert_eq!(fastest.stopped, Some(SearchStopped::Exhausted));
        assert_eq!(fastest.settled, 3);
        assert_eq!(control.work.used(), 3);
        let mut tree = Tree::new(map.g);
        tree.forward_time_capped(map.g, &m, &src, 3600.0, 1.0, 1);
        tree.control = SearchControl {
            work: Arc::new(WorkBudget::new(3)),
            ..SearchControl::default()
        };
        assert_eq!(tree.unsettled_share(map.g, &m, &src, 3600.0), Err(SearchStopped::Exhausted));
        assert_eq!(tree.control.work.used(), 3);
        tree.control = SearchControl::default();
        tree.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(tree.unsettled_share(map.g, &m, &src, 3600.0), Err(SearchStopped::Cancelled));
        assert_eq!(Fastest::new(map.g, &m, &src, 3600.0, &tree.control).stopped, Some(SearchStopped::Cancelled));
    }

    #[test]
    fn cancelling_during_isochrone_sampling_discards_partial_samples() {
        let app = fixture_app();
        let map = &app.maps[0];
        let m = map.metric(&Params::builtin("direct", None).unwrap());
        let src = map.snap(&m, [-90.259, 38.6076]).unwrap();
        let mut tree = Tree::new(map.g);
        tree.forward_time_capped(map.g, &m, &src, 60.0, 1.5, 1000);
        let mut visits = 0;
        let result = tree.timed_streets(
            map.g,
            &m,
            &src,
            Sampling {
                seconds: 60.0,
                step: 10.0,
                top_speed: 10.0,
                margin: 100.0,
            },
            None,
            |_, _| {
                visits += 1;
                tree.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            },
            |_| {},
        );
        assert_eq!(result.unwrap_err(), SearchStopped::Cancelled);
        assert_eq!(visits, 1);
    }

    #[test]
    fn cap_retries_do_not_add_cached_weight_arrays() {
        let app = cap_app();
        let map = &app.maps[0];
        let calm = map.metric(&Params::builtin("safer", None).unwrap());
        map.metric(&Params::builtin("direct", None).unwrap());
        let count = || map.metrics.read().unwrap().values().filter_map(|m| m.get()).filter(|m| m.is_cached()).count();
        let before = count();
        let (a, b) = cap_ends(&app);
        let (route, retry) = map
            .search_capped_controlled(&calm, &map.snap(&calm, a).unwrap(), &map.snap(&calm, b).unwrap(), &SearchControl::default())
            .unwrap();
        assert!(route.distance < 2200.0);
        assert!(retry.p.distance_influence > calm.p.distance_influence);
        assert_eq!(count(), before, "request retries must stay lazy");
    }

    #[test]
    fn calm_cap_retries_keep_request_costs_and_reach_agrees() {
        let app = cap_app();
        let map = &app.maps[0];
        let p = Params::builtin("safer", None).unwrap();
        let a = crate::support::at(map.g, 0, 0.5);
        let b = crate::support::at(map.g, 2, 0.5);
        let avoid: Avoid = serde_json::from_value(json!([{"id":"start","point":a.point,"radius":1,"penalty":120}])).unwrap();
        let resolved = avoid.resolve(map, &p);
        let (route, retry) = map.search_capped_controlled(&resolved.metric, &a, &b, &SearchControl::default()).unwrap();
        assert!(retry.p.distance_influence > p.distance_influence);
        let retry_base = Metric::lazy(map.g, retry.p.clone());
        crate::support::close(f64::from(retry.weight(a.edge * 2) - retry_base.weight(a.edge * 2)), 120.0, "cap keeps overlay");
        let found = Search::new(map.g).route(map.g, &retry, &a, &b).unwrap();
        crate::support::close(f64::from(route.weight), f64::from(found.weight), "cap retry weight");
        let body = json!({"waypoints":[a.point,b.point],"avoid":[{"id":"start","point":a.point,"radius":1}]});
        let answer = app.route(&crate::street::read(body.clone()).unwrap()).unwrap();
        assert_eq!(answer["avoid"], json!({"matched":["start"],"used":["start"]}));
        let reach = app
            .matrix(&crate::street::read(json!({"from":a.point,"to":[b.point],"maxDuration":3600,"avoid":body["avoid"]})).unwrap())
            .unwrap();
        assert_eq!(reach["results"][0]["distance"].as_f64(), answer["distance"].as_f64());
        assert_eq!(reach["results"][0]["duration"].as_f64(), answer["duration"].as_f64());
        assert_eq!(reach["avoid"], json!({"matched":["start"]}));
    }

    #[test]
    fn concurrent_metric_initialization_builds_once_per_key() {
        let map = Map::new(crate::test_util::fixture_graph());
        let barrier = Barrier::new(8);
        let metrics = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        map.metric(&Params::builtin("safer", None).unwrap())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(
            metrics.iter().all(|m| Arc::ptr_eq(m, &metrics[0])),
            "every caller receives the single initialized metric"
        );
    }

    fn strip_route_ms(mut v: Value) -> Value {
        if let Some(meta) = v.get_mut("meta").and_then(Value::as_object_mut) {
            meta.remove("ms");
        }
        v
    }

    #[test]
    fn parallel_multi_stop_matches_sequential_byte_for_byte() {
        let g = crate::test_util::fixture_graph();
        let seq_app = App::new(g).with_workers(1);
        let par_app = App::new(g).with_workers(8);

        let p0 = [-90.2640, 38.6095];
        let p1 = [-90.2585, 38.6076];
        let p2 = [-90.2535, 38.6062];
        let p3 = [-90.2485, 38.6050];
        let p4 = [-90.2425, 38.6032];
        let p5 = [-90.2500, 38.6090];
        let p6 = [-90.2610, 38.6045];

        let cases: Vec<(&str, Value)> = vec![
            ("bike_2leg_safer", json!({"waypoints": [p0, p2, p4], "mode": "bike", "profile": "safer"})),
            (
                "bike_4leg_direct",
                json!({"waypoints": [p0, p1, p2, p3, p4], "mode": "bike", "profile": "direct"}),
            ),
            (
                "bike_6leg_explore",
                json!({"waypoints": [p0, p1, p2, p3, p4, p5, p6], "mode": "bike", "profile": "explore"}),
            ),
            (
                "bike_4leg_scofflaw",
                json!({"waypoints": [p0, p2, p4, p5, p6], "mode": "bike", "profile": "scofflaw"}),
            ),
            (
                "walk_4leg_sides_on",
                json!({"waypoints": [p0, p1, p2, p3, p4], "mode": "walk", "profile": "chill", "sides": true}),
            ),
            (
                "walk_4leg_sides_off",
                json!({"waypoints": [p0, p1, p2, p3, p4], "mode": "walk", "profile": "direct", "sides": false}),
            ),
            (
                "custom_prefs_4leg",
                json!({
                    "waypoints": [p0, p1, p2, p3, p4],
                    "mode": "bike",
                    "profile": "safer",
                    "preferences": {"busy": 0.4, "parks": 1.8},
                    "modifiers": {"cargo": true}
                }),
            ),
            (
                "pass_by_multi_leg",
                json!({
                    "waypoints": [
                        p0,
                        {"point": p1, "pass": true, "id": "pb1", "maxExtraDuration": 180},
                        p2,
                        {"point": p3, "pass": true, "id": "pb2", "within": 60},
                        p4
                    ],
                    "mode": "bike",
                    "profile": "safer"
                }),
            ),
            (
                "avoid_overlay_4leg",
                json!({
                    "waypoints": [p0, p1, p2, p3, p4],
                    "mode": "bike",
                    "profile": "safer",
                    "avoid": [
                        {"id": "soft", "point": p2, "radius": 40, "penalty": 180},
                        {"id": "hard", "point": [-90.2560, 38.6070], "radius": 30, "hard": true}
                    ]
                }),
            ),
            (
                "headings_4leg",
                json!({
                    "waypoints": [
                        {"point": p0, "heading": 90, "headingTolerance": 60},
                        p1,
                        {"point": p2, "heading": 90, "headingTolerance": 60},
                        p3,
                        p4
                    ],
                    "mode": "bike",
                    "profile": "direct"
                }),
            ),
            (
                "car_4leg_sequential",
                json!({"waypoints": [p0, p1, p2, p3, p4], "mode": "car", "profile": "fastest"}),
            ),
        ];

        for (label, raw) in cases {
            let body: RouteBody = crate::street::read(raw).unwrap();
            let seq_ctrl = SearchControl::request();
            let par_ctrl = SearchControl::request();
            let seq = strip_route_ms(seq_app.route_controlled(&body, &seq_ctrl).unwrap());
            let par = strip_route_ms(par_app.route_controlled(&body, &par_ctrl).unwrap());
            assert_eq!(par, seq, "{label}: parallel JSON diverged from sequential");
            assert_eq!(
                serde_json::to_vec(&par).unwrap(),
                serde_json::to_vec(&seq).unwrap(),
                "{label}: serialized JSON bytes diverged"
            );
            assert_eq!(par_ctrl.work.used(), seq_ctrl.work.used(), "{label}: work.used mismatch");
            assert_eq!(par_ctrl.work.legs(), seq_ctrl.work.legs(), "{label}: work.legs mismatch");
            assert_eq!(par_app.admission.search.available_permits(), 8, "{label}: leaked permit");
        }
    }

    #[test]
    fn parallel_multi_stop_tt_cch_skips_short_and_parallelizes_four_plus_legs() {
        use sidewinder_core::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, turn_table, weights};
        use sidewinder_core::test_support::{Network, at};

        let side = 16usize;
        let mut nodes = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                nodes.push([-900_000_000 + x as i32 * 5000, 380_000_000 + y as i32 * 5000]);
            }
        }
        let mut net = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = (y * side + x) as u32;
                if x + 1 < side {
                    net.edge(a, a + 1);
                }
                if y + 1 < side {
                    net.edge(a, a + side as u32);
                }
            }
        }
        let g: &'static graph::Graph = Box::leak(Box::new(net.build()));
        let dir = crate::test_util::Temp::new();
        let j = Junctions::of(g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let id = h.id();
        let hier_path = dir.0.join("grid.swmap.hier");
        h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
        let p = Params::builtin("direct", None).unwrap();
        let wp = weights::Profile::of(g, "direct", &p);
        let wc = weights::customize(g, &h, &down, &wp);
        weights::write(&weights::path_for(&hier_path, &wp), g, &id, &wp, &wc, &json!({})).unwrap();
        let tp = turn_table::Profile::of(g, "direct", &p).unwrap();
        let tc = turn_table::customize(g, &h, &down, &tp);
        turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();
        let pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier_path, g).unwrap());

        let seq_app = App::of(Map::new(g).with_hierarchy(Some(pool.clone()))).with_workers(1);
        let par_app = App::of(Map::new(g).with_hierarchy(Some(pool))).with_workers(8);

        let n_edges = g.n_edges();
        let wps: Vec<[f64; 2]> = [0, n_edges / 5, (2 * n_edges) / 5, (3 * n_edges) / 5, (4 * n_edges) / 5, n_edges - 1]
            .into_iter()
            .map(|e| at(g, e as u32, 0.5).point)
            .collect();

        // 2-leg plain TT-CCH stays sequential (fast path never borrows helpers);
        // 5-leg TT-CCH runs in parallel and matches sequential byte-for-byte.
        let body_2: RouteBody = crate::street::read(json!({"waypoints": &wps[..3], "profile": "direct"})).unwrap();
        let seq_2 = strip_route_ms(seq_app.route(&body_2).unwrap());
        let done = AtomicBool::new(false);
        let min_permits = AtomicUsize::new(8);
        let par_2 = std::thread::scope(|s| {
            let watcher = s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    min_permits.fetch_min(par_app.admission.search.available_permits(), Ordering::Relaxed);
                    std::thread::yield_now();
                }
            });
            let out = strip_route_ms(par_app.route(&body_2).unwrap());
            done.store(true, Ordering::Relaxed);
            watcher.join().unwrap();
            out
        });
        assert_eq!(par_2, seq_2, "tt_2leg: TT-CCH multi-stop diverged");
        assert_eq!(min_permits.load(Ordering::Relaxed), 8, "tt_2leg: borrowed helpers on 2-leg static TT-CCH");

        let body_5: RouteBody = crate::street::read(json!({"waypoints": &wps[..], "profile": "direct"})).unwrap();
        let seq_5 = strip_route_ms(seq_app.route(&body_5).unwrap());
        let par_5 = strip_route_ms(par_app.route(&body_5).unwrap());
        assert_eq!(par_5, seq_5, "tt_5leg: TT-CCH multi-stop diverged");
        assert_eq!(par_app.admission.search.available_permits(), 8);
    }

    #[test]
    fn parallel_multi_stop_returns_lowest_index_leg_error_deterministically() {
        // Grid A (30x30 = 1740 edges = 3480 directed edges) and disconnected Grid B
        // (11x11 = 220 edges = 440 directed edges, >= MIN_NETWORK_EDGES = 200)
        // separated by > 1 km so island relocation cannot bridge them.
        // Under `max_settled = 500`:
        // - A search starting on Grid B targeting Grid A exhausts all <=440 directed
        //   edges and returns `no_route` (faster than 500 settles).
        // - A corner-to-corner or cross-grid search starting on Grid A hits
        //   `max_settled = 500` and returns `search_exhausted`.
        let mut nodes = Vec::new();
        for (side, x0) in [(30u32, 0i32), (11u32, 500_000i32)] {
            for i in 0..side * side {
                nodes.push([x0 + (i % side) as i32 * 10_000, (i / side) as i32 * 10_000]);
            }
        }
        let mut n = crate::support::Network::new(&nodes);
        for (side, first) in [(30u32, 0u32), (11u32, 900u32)] {
            for i in 0..side * side {
                let (x, y) = (i % side, i / side);
                if x + 1 < side {
                    n.edge(first + i, first + i + 1);
                }
                if y + 1 < side {
                    n.edge(first + i, first + i + side);
                }
            }
        }
        let g: &'static graph::Graph = Box::leak(Box::new(n.build()));
        let seq_app = App::of(Map::new(g)).with_workers(1);
        let par_app = App::of(Map::new(g)).with_workers(8);

        let a_sw = [0.0005, 0.0005];
        let a_near = [0.0015, 0.0005];
        let a_ne = [0.0285, 0.0285];
        let b_sw = [0.0505, 0.0005];
        let b_near = [0.0515, 0.0005];

        let tight_ctrl = || SearchControl {
            max_settled: 500,
            ..SearchControl::request()
        };
        let cases: &[(&str, &[[f64; 2]], &str)] = &[
            // Leg 0 (`a_sw -> a_ne`): `search_exhausted` (500 settles);
            // Leg 2 (`b_sw -> a_sw`): `no_route` (<=440 settles, finishes faster on helper!).
            ("leg0_exhausted_later_leg_no_route", &[a_sw, a_ne, b_sw, a_sw], "search_exhausted"),
            // Leg 0 (`b_sw -> a_sw`): `no_route`; Leg 1 (`a_sw -> a_ne`): `search_exhausted`.
            ("leg0_no_route_leg1_exhausted", &[b_sw, a_sw, a_ne], "no_route"),
            // Leg 0 ok (`a_sw -> a_near`), Leg 1 `search_exhausted`, Leg 2 `no_route`.
            ("leg0_ok_leg1_exhausted_leg2_no_route", &[a_sw, a_near, b_sw, a_sw], "search_exhausted"),
            // Leg 0 ok (`b_sw -> b_near`), Leg 1 `no_route`, Leg 2 `search_exhausted`.
            ("leg0_ok_leg1_no_route_leg2_exhausted", &[b_sw, b_near, a_sw, a_ne], "no_route"),
        ];

        for &(label, pts, expected_code) in cases {
            let body: RouteBody = crate::street::read(json!({"waypoints": pts, "profile": "direct"})).unwrap();
            let seq_err = seq_app.route_controlled(&body, &tight_ctrl()).unwrap_err();
            assert_eq!(seq_err.code, expected_code, "{label}: sequential baseline error");
            for run in 0..20 {
                let ctrl = tight_ctrl();
                let par_err = par_app.route_controlled(&body, &ctrl).unwrap_err();
                assert_eq!(par_err.code, seq_err.code, "{label} run {run}: wrong error code");
                assert_eq!(par_err.status, seq_err.status, "{label} run {run}: wrong status");
                assert_eq!(par_err.message, seq_err.message, "{label} run {run}: wrong message");
                assert!(!ctrl.cancelled.load(Ordering::Relaxed), "{label}: mutated caller cancelled");
                assert_eq!(par_app.admission.search.available_permits(), 8, "{label}: leaked permit");
            }
        }
    }

    #[test]
    fn parallel_multi_stop_respects_helper_reserve_and_zero_helper_fallback() {
        let g = crate::test_util::fixture_graph();
        let seq_app = App::new(g).with_workers(1);
        let par_app = Arc::new(App::new(g).with_workers(8));
        assert_eq!(par_app.admission.helper_reserve(), 2);

        let body: RouteBody = crate::street::read(json!({
            "waypoints": [
                [-90.2640, 38.6095],
                [-90.2585, 38.6076],
                [-90.2535, 38.6062],
                [-90.2485, 38.6050],
                [-90.2425, 38.6032]
            ],
            "mode": "bike",
            "profile": "safer"
        }))
        .unwrap();
        let expected = strip_route_ms(seq_app.route(&body).unwrap());

        // 1. Only reserved permits remain (6 of 8 held): 0 helpers borrowed, exact parity, reserve untouched.
        let held_non_reserved = par_app.admission.search.clone().try_acquire_many_owned(6).unwrap();
        assert_eq!(par_app.admission.search.available_permits(), 2);
        let done = AtomicBool::new(false);
        let min_permits = AtomicUsize::new(2);
        let got = std::thread::scope(|s| {
            let watcher = s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    min_permits.fetch_min(par_app.admission.search.available_permits(), Ordering::Relaxed);
                    std::thread::yield_now();
                }
            });
            let out = strip_route_ms(par_app.route(&body).unwrap());
            done.store(true, Ordering::Relaxed);
            watcher.join().unwrap();
            out
        });
        assert_eq!(got, expected);
        assert_eq!(min_permits.load(Ordering::Relaxed), 2, "helper borrowing dipped into reserve");
        drop(held_non_reserved);
        assert_eq!(par_app.admission.search.available_permits(), 8);

        // 2. All 8 permits held (0 available): falls back cleanly without deadlock.
        let held_all = par_app.admission.search.clone().try_acquire_many_owned(8).unwrap();
        assert_eq!(strip_route_ms(par_app.route(&body).unwrap()), expected);
        drop(held_all);
        assert_eq!(par_app.admission.search.available_permits(), 8);

        // 3. Heavy concurrent multi-stop fan-out across 8 threads completes without deadlock or divergence.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let app = par_app.clone();
                    let body = &body;
                    let expected = &expected;
                    s.spawn(move || {
                        let out = strip_route_ms(app.route(body).unwrap());
                        assert_eq!(&out, expected);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
        });
        assert_eq!(par_app.admission.search.available_permits(), 8);
    }

    #[test]
    fn abort_all_on_drop_trips_all_flags_only_when_armed() {
        let aborts: Vec<Arc<AtomicBool>> = (0..4).map(|_| Arc::new(AtomicBool::new(false))).collect();
        {
            let mut guard = AbortAllOnDrop { aborts: &aborts, armed: true };
            guard.armed = false;
        }
        assert!(aborts.iter().all(|a| !a.load(Ordering::Relaxed)), "disarmed guard must not abort");

        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = AbortAllOnDrop { aborts: &aborts, armed: true };
            panic!("simulated worker panic");
        }));
        assert!(panic_res.is_err());
        assert!(
            aborts.iter().all(|a| a.load(Ordering::Relaxed)),
            "armed guard must trip every sibling abort flag on unwind"
        );
    }

    #[test]
    #[ignore = "requires SECURITY_GRAPH, runs long loop/sketch requests"]
    fn long_loop_and_sketch_return_only_trimmed_workspaces() {
        let path = std::env::var("SECURITY_GRAPH").expect("SECURITY_GRAPH");
        let g = Box::leak(Box::new(graph::load(std::path::Path::new(&path)).unwrap()));
        let app = App::new(g).with_lazy_weights();
        let map = &app.maps[0];
        let metric = map.metric(&Params::builtin("direct", None).unwrap());
        let start = map.snap(&metric, [-122.4194, 37.7749]).unwrap();
        let end = map.snap(&metric, [-119.6982, 34.4208]).unwrap();
        let mut search = Search::new(g);
        search.route(g, &metric, &start, &end);
        let before = search.bytes();
        assert!(before > 32 * 1024 * 1024, "the retention test must cross the threshold");
        map.return_search(search);
        let after = map.searches.lock().unwrap()[0].bytes();
        assert!(after <= 32 * 1024 * 1024);
        let loop_body: crate::LoopBody = crate::street::read(json!({"from":[-122.4194,37.7749],"distance":100000,"seed":5})).unwrap();
        let sketch_body: crate::SketchBody =
            crate::street::read(json!({"line":[[-122.4194,37.7749],[-122.2727,37.8715],[-122.04,37.37]],"profile":"safer"})).unwrap();
        for endpoint in ["loop", "sketch"] {
            let _ = if endpoint == "loop" {
                app.loop_route(&loop_body)
            } else {
                app.sketch(&sketch_body)
            };
            let bytes: Vec<_> = app.maps[0].searches.lock().unwrap().iter().map(Search::bytes).collect();
            assert!(!bytes.is_empty());
            assert!(bytes.iter().all(|&n| n <= 32 * 1024 * 1024));
        }
    }

    #[test]
    fn character_places_simplifies_polylines_enforces_query_cap_and_stops_on_cancel() {
        use crate::place_source::{Along, AlongAsk, PlaceSource};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // 1. Polyline simplification caps dense wiggly 1,000-vertex highlight lines to <= 256 vertices.
        let zigzag: Vec<[f64; 2]> = (0..1000).map(|i| [f64::from(i) * 0.0001, if i % 2 == 0 { 0.0 } else { 0.0002 }]).collect();
        let simp = simplify_highlight_line(&zigzag, CHARACTER_HIGHLIGHT_SIMPLIFY_M, MAX_CHARACTER_HIGHLIGHT_VERTS);
        assert!(simp.len() <= MAX_CHARACTER_HIGHLIGHT_VERTS, "got {} verts", simp.len());
        assert_eq!(simp.first(), zigzag.first());
        assert_eq!(simp.last(), zigzag.last());

        // 2. Query cap, wall-clock deadline, and cancellation handling in `attach_character_places`.
        struct CountingPlaces {
            calls: Arc<AtomicUsize>,
            cancel_on_call: Option<(usize, Arc<AtomicBool>)>,
        }
        impl PlaceSource for CountingPlaces {
            fn along(&self, line: &[[f64; 2]], _ask: &AlongAsk) -> Result<Option<Along>, &'static str> {
                assert!(line.len() <= MAX_CHARACTER_HIGHLIGHT_VERTS);
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some((at_n, flag)) = &self.cancel_on_call
                    && n >= *at_n
                {
                    flag.store(true, Ordering::SeqCst);
                }
                Ok(None)
            }
            fn outline(&self, _near: [f64; 2], _id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
                None
            }
        }

        let nodes: Vec<[i32; 2]> = (0..=2).map(|k| [k * 9000, 0]).collect();
        let mut net = crate::support::Network::new(&nodes);
        net.edge(0, 1);
        net.edge(1, 2);
        let g: &'static sidewinder_core::graph::Graph = Box::leak(Box::new(net.build()));

        let make_answer = || RouteAnswer {
            areas: None,
            distance: 0,
            duration: 0,
            ascent: 0,
            descent: 0,
            geometry: crate::shape::RouteGeometry::Polyline(String::new()),
            steps: None,
            classes: None,
            infra: None,
            crossings: None,
            summary: Some(sidewinder_core::summary::RouteSummary {
                character: Some(sidewinder_core::summary::CharacterSummary {
                    culture: Default::default(),
                    custom: Default::default(),
                    food: Default::default(),
                    highlights: vec![
                        sidewinder_core::summary::CharacterHighlight {
                            from: 0,
                            length: 300.0,
                            places: None,
                            street: "Main St".into(),
                            themes: vec!["vibrant".into()],
                            to: 1,
                        },
                        sidewinder_core::summary::CharacterHighlight {
                            from: 1,
                            length: 300.0,
                            places: None,
                            street: "Oak Ave".into(),
                            themes: vec!["food".into()],
                            to: 2,
                        },
                        sidewinder_core::summary::CharacterHighlight {
                            from: 2,
                            length: 300.0,
                            places: None,
                            street: "Elm St".into(),
                            themes: vec!["culture".into()],
                            to: 3,
                        },
                    ],
                    indie: Default::default(),
                    nightlife: Default::default(),
                    vibrant: Default::default(),
                    waterfront: Default::default(),
                }),
                ..Default::default()
            }),
            explanation: None,
            liberties: None,
            parks: None,
            passes: None,
            pass_places: None,
            avoid: None,
            refs: None,
            attribution: None,
            meta: None,
            profile: None,
            alternatives: None,
            baseline_comparison: None,
            budget: None,
        };
        let lines = vec![
            vec![[0.0, 0.0], [0.003, 0.0]],
            vec![[0.003, 0.0], [0.006, 0.0]],
            vec![[0.006, 0.0], [0.009, 0.0]],
        ];

        // Cancel on first call -> stops before highlights 2 and 3.
        let calls_cancel = Arc::new(AtomicUsize::new(0));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let app_cancel = App::of(Map::new(g)).with_place_source(Arc::new(CountingPlaces {
            calls: calls_cancel.clone(),
            cancel_on_call: Some((1, cancel_flag.clone())),
        }));
        let ctrl = SearchControl {
            cancelled: cancel_flag,
            ..SearchControl::request()
        };
        let mut ans = make_answer();
        let mut meta = app_cancel.meta_typed(Instant::now(), None, &[]);
        let mut attr = Attribution::Owned(Vec::new());
        let mut budget = CharacterPlacesBudget::new();
        app_cancel.attach_character_places(&mut ans, &lines, &mut meta, &mut attr, None, None, &ctrl, &mut budget);
        assert_eq!(calls_cancel.load(Ordering::SeqCst), 1);

        // Query cap of 2 stops before the 3rd highlight (and shares across calls).
        let calls_cap = Arc::new(AtomicUsize::new(0));
        let app_cap = App::of(Map::new(g)).with_place_source(Arc::new(CountingPlaces {
            calls: calls_cap.clone(),
            cancel_on_call: None,
        }));
        let mut ans2 = make_answer();
        let mut budget2 = CharacterPlacesBudget::with_limits(std::time::Duration::from_secs(2), 2);
        app_cap.attach_character_places(&mut ans2, &lines, &mut meta, &mut attr, None, None, &SearchControl::request(), &mut budget2);
        assert_eq!(calls_cap.load(Ordering::SeqCst), 2);
        assert_eq!(budget2.remaining_queries, 0);

        // Expired wall-clock deadline performs zero queries.
        let calls_deadline = Arc::new(AtomicUsize::new(0));
        let app_deadline = App::of(Map::new(g)).with_place_source(Arc::new(CountingPlaces {
            calls: calls_deadline.clone(),
            cancel_on_call: None,
        }));
        let mut ans3 = make_answer();
        let mut budget3 = CharacterPlacesBudget::with_limits(std::time::Duration::ZERO, 12);
        app_deadline.attach_character_places(&mut ans3, &lines, &mut meta, &mut attr, None, None, &SearchControl::request(), &mut budget3);
        assert_eq!(calls_deadline.load(Ordering::SeqCst), 0);
    }
}
