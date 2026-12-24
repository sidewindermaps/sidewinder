//! `POST /v1/corridors`: discover reachable street-character corridors within
//! a travel-time budget from a starting point (docs/API.md).

use super::*;
use crate::admission::{queue_started, run_within_limits};
use crate::place_source::{AlongAsk, OpenFilter};
use crate::route::character_highlight_filter;
use crate::shape::Attribution;
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::corridors::{self, CorridorsQuery};
use sidewinder_core::graph;
use sidewinder_core::search::{SearchControl, Tree};
use std::sync::atomic::Ordering as AtomicOrdering;

/// Minimum and maximum `maxDuration` in seconds.
pub const MIN_MAX_DURATION_S: f64 = 60.0;
pub const MAX_MAX_DURATION_S: f64 = 3600.0;
pub const DEFAULT_MAX_DURATION_S: f64 = 1200.0;

/// Minimum, maximum, and default `limit`.
pub const MIN_LIMIT: usize = 1;
pub const MAX_LIMIT: usize = 20;
pub const DEFAULT_LIMIT: usize = 8;

/// Maximum entries accepted in `themes`.
pub const MAX_THEMES: usize = 32;

/// Per-corridor polyline query cap, total request query cap, and wall-clock
/// deadline guard for `includePlaces` enrichment.
const MAX_POLYLINES_PER_CORRIDOR: usize = 3;
const MAX_PLACE_QUERIES: usize = 24;
const INCLUDE_PLACES_BUDGET: Duration = Duration::from_secs(2);

fn default_max_duration() -> f64 {
    DEFAULT_MAX_DURATION_S
}

fn default_limit() -> usize {
    DEFAULT_LIMIT
}

/// Request body for `POST /v1/corridors`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CorridorsBody {
    pub from: Vec<f64>,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// Maximum travel time from `from`, seconds (`60..=3600`, default `1200`).
    #[serde(default = "default_max_duration")]
    pub max_duration: f64,
    /// Street-character themes to discover (omitted or empty = all channels in `.char`).
    #[serde(default)]
    pub themes: Vec<String>,
    /// Optional local wall-clock time (`YYYY-MM-DDTHH:MM[:SS]`, no UTC `Z` or offset)
    /// for `.char` time-of-day activity ranking and `includePlaces` opening-hours filtering.
    #[serde(default, deserialize_with = "crate::tradeoffs::optional_some")]
    pub at: Option<String>,
    /// Maximum number of corridors returned (`1..=20`, default `8`).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Attach up to 3 representative venues per corridor from the mounted place source (default `false`).
    #[serde(default)]
    pub include_places: bool,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { CorridorsBody => Corridors }

impl CorridorsBody {
    fn validate(&self) -> Result<Option<[f32; 4]>, Problem> {
        let p = &self.street().params;
        if self.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if !self.max_duration.is_finite() || !(MIN_MAX_DURATION_S..=MAX_MAX_DURATION_S).contains(&self.max_duration) {
            return Err(Problem::bad(format!(
                "maxDuration must be a finite number from {MIN_MAX_DURATION_S} to {MAX_MAX_DURATION_S} seconds."
            )));
        }
        if !(MIN_LIMIT..=MAX_LIMIT).contains(&self.limit) {
            return Err(Problem::bad(format!("limit must be an integer from {MIN_LIMIT} to {MAX_LIMIT}.")));
        }
        if self.themes.len() > MAX_THEMES {
            return Err(Problem::bad(format!("themes can list at most {MAX_THEMES} entries.")));
        }
        for raw in &self.themes {
            if raw.is_empty() {
                return Err(Problem::bad("themes entries cannot be empty."));
            }
            if graph::builtin_channel_index(raw).is_none()
                && let Err(msg) = graph::validate_channel_name(raw)
            {
                return Err(Problem::bad(format!("Invalid theme {}: {msg}.", street::sanitize_field(raw))));
            }
        }
        street::parse_at_param(self.at.as_deref(), p.is_car())
    }
}

struct ResolvedThemes {
    names: Vec<String>,
    slots: Vec<(usize, String)>,
}

/// Validates requested `themes` against the 6 built-in channels and `map`'s
/// loaded `.char` sidecar, returning resolved theme names and `.char` slots.
fn resolve_themes(requested: &[String], map: &Map) -> Result<ResolvedThemes, Problem> {
    if requested.is_empty() {
        let Some(ch) = map.g.character.as_ref() else {
            return Ok(ResolvedThemes {
                names: Vec::new(),
                slots: Vec::new(),
            });
        };
        let mut names = Vec::with_capacity(ch.channels.len());
        let mut slots = Vec::with_capacity(ch.channels.len());
        for (slot, meta) in ch.channels.iter().enumerate() {
            names.push(meta.id.clone());
            slots.push((slot, meta.id.clone()));
        }
        return Ok(ResolvedThemes { names, slots });
    }

    let mut names = Vec::with_capacity(requested.len());
    let mut slots = Vec::with_capacity(requested.len());
    for raw in requested {
        if names.iter().any(|existing: &String| existing == raw) {
            continue;
        }
        let is_builtin = graph::builtin_channel_index(raw).is_some();
        if let Some(slot) = map.g.char_channel_slot(raw) {
            names.push(raw.clone());
            slots.push((slot, raw.clone()));
        } else if is_builtin {
            // Built-in theme is valid even if this region has no `.char` sidecar
            // (or omits this built-in channel); the query simply finds no corridors for it.
            names.push(raw.clone());
        } else if !map.g.has_character() {
            return Err(Problem::bad(format!(
                "Unknown theme {} for region {} (no street-character sidecar is loaded).",
                street::sanitize_field(raw),
                map.region
            )));
        } else {
            return Err(Problem::bad(format!(
                "Unknown theme {} for region {}.",
                street::sanitize_field(raw),
                map.region
            )));
        }
    }
    Ok(ResolvedThemes { names, slots })
}

impl App {
    pub fn corridors(&self, body: &CorridorsBody) -> Result<Value, Problem> {
        self.corridors_controlled(body, &SearchControl::request())
    }

    pub fn corridors_controlled(&self, body: &CorridorsBody, control: &SearchControl) -> Result<Value, Problem> {
        self.corridors_controlled_inner(body, control, false)
    }

    fn corridors_controlled_inner(&self, body: &CorridorsBody, control: &SearchControl, with_profile: bool) -> Result<Value, Problem> {
        let started = Instant::now();
        let from = point(&body.from)?;
        let tod_weights = body.validate()?;
        let street = body.street();
        let mut p = street.params.clone();
        if let Some(sides) = body.sides {
            p.sides = sides;
        }

        let map = self
            .maps
            .iter()
            .find(|m| m.owns(from) && m.holds(from))
            .or_else(|| self.maps.iter().find(|m| m.holds(from)))
            .ok_or_else(off_map)?;
        street::validate_character_on_maps(&street.custom_char, &[map])?;
        street::apply_tod_weights_for_maps(&mut p, tod_weights, &[map]);
        let ResolvedThemes {
            names: resolved_themes,
            slots: theme_slots,
        } = resolve_themes(&body.themes, map)?;

        let resolved_avoid = body.avoid.resolve_controlled(map, &p, control)?;
        let m = resolved_avoid.metric.clone();
        let src = map.snap(&m, from)?;

        let mut settled = 0usize;
        let mut truncated = false;
        let mut discovered = if map.g.has_character() && !theme_slots.is_empty() {
            let (mut fwd, aux) = map
                .trees
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| (Tree::new(map.g), Tree::new(map.g)));
            fwd.control = control.clone();
            let query = CorridorsQuery {
                max_duration_s: body.max_duration,
                theme_slots,
                tod_weights,
                limit: body.limit,
            };
            let res = corridors::discover(map.g, &m, &src, &mut fwd, &query);
            map.return_trees(fwd, aux);
            let res = res.map_err(stopped)?;
            settled = res.settled;
            truncated = res.truncated;
            res.corridors
        } else {
            Vec::new()
        };

        let mut attribution = Attribution::Static(&sidewinder_core::credit::MAP);
        let mut place_stamps: Vec<Value> = Vec::new();
        if body.include_places
            && let Some(source) = &self.place_source
        {
            let open_at = body.at.as_deref();
            let open_filter = body.at.as_ref().map(|_| OpenFilter::OpenOrUnknown);
            let mut seen_ids: Vec<String> = Vec::new();
            let mut place_queries = 0usize;
            for corridor in &mut discovered {
                if control.cancelled.load(AtomicOrdering::Relaxed) {
                    return Err(stopped(SearchStopped::Cancelled));
                }
                if place_queries >= MAX_PLACE_QUERIES || started.elapsed() >= INCLUDE_PLACES_BUDGET || control.stop(0).is_some() {
                    break;
                }
                let filter = character_highlight_filter(&corridor.themes);
                let mut rows: Vec<Value> = Vec::with_capacity(3);
                for sub in corridor.geometry.iter().take(MAX_POLYLINES_PER_CORRIDOR) {
                    if rows.len() >= 3 {
                        break;
                    }
                    if control.cancelled.load(AtomicOrdering::Relaxed) {
                        return Err(stopped(SearchStopped::Cancelled));
                    }
                    if place_queries >= MAX_PLACE_QUERIES || started.elapsed() >= INCLUDE_PLACES_BUDGET || control.stop(0).is_some() {
                        break;
                    }
                    if sub.is_empty() {
                        continue;
                    }
                    place_queries += 1;
                    let ask = AlongAsk {
                        corridor: 35.0,
                        limit: 3 - rows.len(),
                        filter: &filter,
                        exclude: &seen_ids,
                        only: None,
                        open_at,
                        open_filter,
                    };
                    let along = match source.along(sub, &ask) {
                        Ok(Some(a)) => a,
                        Ok(None) => continue,
                        Err(_) => break,
                    };
                    if !place_stamps.contains(&along.stamp) {
                        place_stamps.push(along.stamp);
                    }
                    let found = match along.found {
                        Ok(f) => f,
                        Err(_) => break,
                    };
                    let mut sources = 0u64;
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
                    if sources != 0 {
                        attribution.merge(&(found.credits)(sources));
                    }
                }
                if !rows.is_empty() {
                    corridor.places = Some(rows);
                }
            }
        }

        if control.cancelled.load(AtomicOrdering::Relaxed) {
            return Err(stopped(SearchStopped::Cancelled));
        }

        let max_duration = if body.max_duration.fract() == 0.0 {
            json!(body.max_duration as i64)
        } else {
            json!(body.max_duration)
        };
        let mut meta = self.meta(started, Some(settled), &[map]);
        if !place_stamps.is_empty() {
            meta["places"] = json!(place_stamps);
        }
        if truncated {
            meta["truncated"] = json!(true);
        }
        let mut out = json!({
            "attribution": serde_json::to_value(&attribution).expect("attribution"),
            "corridors": discovered,
            "from": from,
            "maxDuration": max_duration,
            "meta": meta,
            "mode": street.mode,
            "themes": resolved_themes,
        });
        if with_profile {
            out["profile"] = street::echo_for_params(self, street, &p, std::slice::from_ref(&map.region));
        }
        if let Some(at) = &body.at {
            out["at"] = json!(at);
            out["activityNote"] = json!(if map.g.has_tod() {
                "Corridor activity reflects local time-of-day periods."
            } else {
                "This region does not include time-of-day activity periods; corridor activity is unattenuated."
            });
        }
        body.avoid.respond(&mut out, &[(&resolved_avoid, None)], false);
        Ok(out)
    }
}

pub(super) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (CorridorsBody, Vec<gates::Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    if app.place_source.is_some() && body.include_places && !uses.contains(&gates::Capability::PLACES) {
        uses.push(gates::Capability::PLACES);
    }
    if let Err(r) = gates::check(&app, &grant, &uses) {
        return *r;
    }
    if let Err(p) = body.validate() {
        return answer(Err(p));
    }
    serve(app, body, queue_started(), QUEUE_WAIT).await
}

async fn serve(app: Arc<App>, body: CorridorsBody, started: Instant, wait: Duration) -> Response {
    if started.elapsed() >= wait {
        return answer(Err(busy()));
    }
    let street = body.street().clone();
    let what = street::log_line("corridors", &street, body.limit);
    let deadline: tokio::time::Instant = (started + wait).into();
    let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, app.admission.isochrone.clone().acquire_owned()).await else {
        eprintln!("{what}: busy after {} ms", (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0);
        return answer(Err(busy()));
    };
    run_within_limits(app, what, started, wait, false, move |app, control| {
        let _slot = slot;
        app.corridors_controlled_inner(&body, control, true)
    })
    .await
}
