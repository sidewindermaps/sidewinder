//! Custom profiles on the server (#84, #87; design notes): their
//! metrics, kept in a bounded cache per map; how each profile's long legs are
//! bounded (`estimate`); `POST /v1/profiles/prepare`; and health's `modes`.

use super::*;
use crate::admission::{queue_started, search_within_limits};
use axum::Extension;
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::graph;
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::landmarks;
use sidewinder_core::preferences::{self, Preferences};

/// Custom profiles' metrics kept per map. A lazy metric is its parameters
/// and a few shared handles (its signal bits are the map's), about 2 KB
/// with its key, and it's made again in microseconds; the cache only spares
/// the choice of estimate. 256 a map is about half a megabyte on each.
pub const CUSTOM_METRICS: usize = 256;

/// A custom profile's long leg with no close estimate on its map (its λ
/// over `POTENTIAL_LAMBDA_MAX`, or none) may settle this many directions,
/// twice the usual (long-trips.md, call 5): it can still answer
/// too_far (its `estimate` says `none` or `preparing`).
pub const PREPARING_SETTLED: usize = 16_000_000;

/// The most a shared estimate is divided by and still counted close
/// (long-trips.md 2.6).
pub const POTENTIAL_LAMBDA_MAX: f32 = 3.0;

/// The least recently used custom metrics are forgotten first.
#[derive(Default)]
pub struct Lru {
    entries: HashMap<String, (Arc<Metric<'static>>, u64)>,
    tick: u64,
}

impl Lru {
    /// The metric kept for `key`, or `make`'s, kept.
    pub fn get_or_make(&mut self, key: String, make: impl FnOnce() -> Arc<Metric<'static>>) -> Arc<Metric<'static>> {
        self.tick += 1;
        let tick = self.tick;
        if let Some((m, used)) = self.entries.get_mut(&key) {
            *used = tick;
            return m.clone();
        }
        if self.entries.len() >= CUSTOM_METRICS
            && let Some(oldest) = self.entries.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        let m = make();
        self.entries.insert(key, (m.clone(), tick));
        m
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Detach under the mutex; the worker drops the retired metrics outside it.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl Map {
    /// A custom profile's metric on this map, from the bounded cache.
    pub(super) fn custom_metric(&self, p: &Params) -> Arc<Metric<'static>> {
        let key = serde_json::to_string(p).unwrap_or_default();
        let mut lru = self.custom.lock().unwrap();
        let m = lru.get_or_make(key, || {
            let mut m = self.bounded_by_any(Metric::lazy(self.g, p.clone())).with_potential(self.potential_for(p));
            m.side_source = self.side_source.clone();
            Arc::new(m)
        });
        drop(lru);
        // A cached profile searched under, as its own or as a bound, is the
        // last evicted.
        if let (Some(cache), Some(e)) = (&self.cache, &m.potential) {
            cache.touch(&e.potentials);
        }
        m
    }

    /// The landmarks and tiles that bound a custom profile best, divided by
    /// its λ against each (`preferences::pick_set`, `pick_tiles`).
    pub(super) fn bounded_by_any(&self, mut m: Metric<'static>) -> Metric<'static> {
        m.tiles = preferences::pick_tiles(&self.tiles, &m.p);
        m.alt = preferences::pick_set(&self.landmarks, &m.p);
        m
    }

    /// Custom metrics kept now (tests).
    pub fn custom_metrics(&self) -> usize {
        self.custom.lock().unwrap().len()
    }

    /// How long legs under `p` are bounded on this map, as the answer's
    /// `estimate` says it, the same on every v2 endpoint: `own` (its own
    /// hierarchy weights or landmarks are loaded), `shared` (another
    /// profile's, divided by λ at most `POTENTIAL_LAMBDA_MAX`), `preparing`
    /// (a customization for this key is queued or running now), or `none`.
    ///
    /// A custom profile with no close estimate and nothing coming says
    /// `none`, whether the region's customizer is off or refused it. Its
    /// long legs still get `PREPARING_SETTLED` (`preparing_leg`).
    pub fn estimate_of(&self, p: &Params) -> &'static str {
        match self.bound_of(p) {
            "preparing" => match &self.cache {
                Some(cache) if cache.preparing_profile(&weights_key(self.g, p), p) => "preparing",
                _ => "none",
            },
            bound => bound,
        }
    }

    /// How `p`'s long legs are bounded here, without asking what's queued:
    /// `preparing` is a custom profile with no close estimate (whatever's
    /// queued), where `estimate_of` says `none` unless one is coming.
    fn bound_of(&self, p: &Params) -> &'static str {
        let m = self.metric(p);
        if let Some(e) = &m.potential {
            if self.hierarchy.as_ref().is_some_and(|h| own_key(h, self.g, &m.p))
                || self.cache.as_ref().is_some_and(|c| c.has_profile(&weights_key(self.g, &m.p), &m.p))
            {
                return "own";
            }
            return if !p.custom || e.divide <= POTENTIAL_LAMBDA_MAX {
                "shared"
            } else {
                "preparing"
            };
        }
        if !p.custom {
            if m.tiles.is_some() {
                return "own";
            }
            return match landmarks::fit(&self.landmarks, &m.p) {
                "own" => "own",
                "weaker" => "shared",
                _ => "none",
            };
        }
        let best = m.tiles.iter().map(|t| t.1).chain(m.alt.iter().map(|a| a.1)).fold(f32::INFINITY, f32::min);
        if best <= POTENTIAL_LAMBDA_MAX { "shared" } else { "preparing" }
    }
}

/// The key of `p`'s own weights on `g` (`weights::Profile::key_hash`).
pub(super) fn weights_key(g: &Graph, p: &Params) -> String {
    sidewinder_core::hierarchy::weights::Profile::of(g, "", p).key_hash()
}

/// Whether the pool holds weights customized for `p`'s own key.
fn own_key(pool: &Pool, g: &Graph, p: &Params) -> bool {
    let profile = sidewinder_core::hierarchy::weights::Profile::of(g, "", p);
    let hash = profile.key_hash();
    let key = profile.key();
    pool.profiles.iter().any(|x| x.key_hash == hash && x.key == key)
}

/// Whether a route's leg from `a` to `b` under `p` gets the larger work
/// limit: a custom profile, a long leg, and no close estimate on its map.
pub(super) fn preparing_leg(map: &Map, p: &Params, a: [f64; 2], b: [f64; 2]) -> bool {
    p.custom && graph::haversine(a, b) >= f64::from(p.long_leg_m) && map.bound_of(p) == "preparing"
}

/// Whether a custom profile's long leg from `a` to `b`, searched already,
/// was costly enough to ask for its own weights (#84): its first search
/// (`Ladder::first`: the profile's own, before Direct's reference and the
/// detour cap's retries, which its own weights don't speed up) settled the
/// region customizer's `after_settled` or more, whatever its λ, whether it
/// answered, ran out or was cancelled. A loose estimate within λ 3 can
/// cost far more than its λ says; the profile's own weights make it exact.
pub(super) fn costly_leg(map: &Map, p: &Params, a: [f64; 2], b: [f64; 2], first: usize) -> bool {
    let Some(cache) = &map.cache else { return false };
    p.custom && graph::haversine(a, b) >= f64::from(p.long_leg_m) && first >= cache.after_settled()
}

/// One line a custom profile's long leg where the region's customizer is
/// on: its first search's work against the threshold, so the threshold can
/// be set from the server's log (`--customize-after-settled`).
pub(super) fn log_long_leg(map: &Map, p: &Params, a: [f64; 2], b: [f64; 2], first: usize) {
    if let Some(cache) = &map.cache
        && p.custom
        && graph::haversine(a, b) >= f64::from(p.long_leg_m)
    {
        eprintln!(
            "customizer {}: custom long leg of {:.0} km, first search settled {first} (asks at {})",
            map.region(),
            graph::haversine(a, b) / 1000.0,
            cache.after_settled()
        );
    }
}

impl Map {
    /// Asks the region's customizer for `p`'s own weights (#87, milestone
    /// 6; #84), when it's on and `p` is a custom profile, whatever bounds it
    /// here now: whether they're cached, queued or being made now.
    pub fn prepare(&self, p: &Params) -> bool {
        let Some(cache) = &self.cache else { return false };
        if !p.custom {
            return false;
        }
        match self.bound_of(p) {
            "own" => true,
            // A custom profile's metric is its own parameters (`metric`).
            // Wide: nothing bounds it within λ 3, and it comes first.
            "preparing" => cache.request(&weights_key(self.g, p), p),
            // Mild: bounded within λ 3 meanwhile; it yields to wide ones.
            _ => cache.request_as(&weights_key(self.g, p), p, true),
        }
    }

    /// `p`'s estimate as prepare answers it: `estimate_of`, but `preparing`
    /// while its own weights are queued or being made, even where its long
    /// legs are bounded within λ 3 meanwhile (which routes still say as
    /// `shared`).
    pub fn prepare_estimate(&self, p: &Params) -> &'static str {
        match self.estimate_of(p) {
            "shared" if p.custom && self.cache.as_ref().is_some_and(|c| c.preparing_profile(&weights_key(self.g, p), p)) => "preparing",
            e => e,
        }
    }
}

/// `POST /v1/profiles/prepare` (#87, milestone 6; #84; naming.md): a rider
/// saved a custom profile, so its own weights are made now in every region
/// whose customizer is on, whatever bounds its long legs today. Answers 202
/// at once with the profile's id and its estimate over those regions, the
/// worst of them: `own` (made already, or a built-in's), `preparing`
/// (queued or being made: a minute or two), `shared` (nothing coming, but
/// its long legs are bounded within 3 times meanwhile), or `none` (nothing
/// coming: no region's customizer is on, or the server refused it for now).
///
/// Only an internal key queues anything; any other gets the estimate as it
/// stands, as if the customizer were off for it. Run under the same
/// limits as the other endpoints.
pub(super) async fn prepare_handler(
    State(app): State<Arc<App>>,
    Extension(crate::gates::Grant { access, .. }): Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return unreadable(e),
    };
    let body: Prepare = match street::read_tuned(body, app.walk_params.as_ref()) {
        Ok(b) => b,
        Err(p) => return answer(Err(p)),
    };
    let resolved = street::of(&body.street).clone();
    let may = access == crate::clients::Access::Internal;
    let what = street::log_line("prepare", &resolved, 1);
    let started = Instant::now();
    let out = search_within_limits(app, what, queue_started(), QUEUE_WAIT, false, move |app, _| {
        let p = &resolved.params;
        let on: Vec<&Map> = app.maps.iter().filter(|m| m.cache.is_some()).collect();
        let estimate = on
            .iter()
            .map(|m| {
                if may {
                    m.prepare(p);
                }
                m.prepare_estimate(p)
            })
            .max_by_key(|e| street::estimate_rank(e))
            .unwrap_or("none");
        Ok(json!({"id": resolved.echo()["id"].clone(), "estimate": estimate, "meta": app.meta(started, None, &[])}))
    })
    .await;
    let ok = out.is_ok();
    let mut response = answer(out);
    if ok {
        *response.status_mut() = StatusCode::ACCEPTED;
    }
    response
}

/// A prepare request: only the street choice.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepare {
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

impl street::Request for Prepare {
    const ENDPOINT: street::Endpoint = street::Endpoint::Prepare;
    fn resolved(&mut self, street: sidewinder_core::preferences::Resolved) {
        self.street = Some(street);
    }
}

/// A list of preference names with each old name (deprecated) right after
/// its new one (#150): `vibrant`, then `lively`.
fn with_old_names(names: &[&'static str]) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(names.len() + preferences::OLD_NAMES.len());
    for &n in names {
        out.push(n);
        out.extend(preferences::OLD_NAMES.iter().filter(|(_, now)| *now == n).map(|(old, _)| *old));
    }
    out
}

/// `modes` for health: each mode's profiles, its preferences, and
/// which preferences each profile takes (a template's that it prices);
/// `renamed` maps each old name a request may still send to its new one.
pub fn modes(car: bool) -> Value {
    let mut out = json!({});
    for mode in ["bike", "walk", "car"] {
        if mode == "car" && !car {
            continue;
        }
        let ids = preferences::builtin_ids(mode);
        let profiles: Vec<&str> = ids.iter().map(|(id, _, _)| *id).collect();
        if mode == "car" {
            out[mode] = json!({"profiles": profiles, "preferences": []});
            continue;
        }
        let walk = mode == "walk";
        let names = Preferences::none(walk).names();
        let mut takes = json!({});
        for &(id, model, label) in ids {
            let Ok(base) = Params::builtin(model, None) else { continue };
            let took: Vec<&str> = names
                .iter()
                .copied()
                .filter(|n| Preferences::none(walk).with_step(n, preferences::STEPS).apply(&base, label).is_ok())
                .collect();
            takes[id] = json!(with_old_names(&took));
        }
        let renamed: serde_json::Map<String, Value> = preferences::OLD_NAMES.iter().map(|(old, now)| (old.to_string(), json!(now))).collect();
        out[mode] = json!({"profiles": profiles, "preferences": with_old_names(names), "takes": takes, "renamed": renamed});
    }
    out
}

/// Each map's long-trip pool by region; where its customizer is on (#87,
/// milestone 6), with the profiles `cached` and `preparing` now. Internal
/// health only: an operator's view (a client's is `profile.estimate`).
pub(super) fn hierarchy(app: &App) -> Value {
    let hierarchy: serde_json::Map<String, Value> = app
        .maps
        .iter()
        .map(|map| {
            let pool = match (&map.hierarchy, &map.cache) {
                (Some(pool), Some(cache)) => {
                    let h = cache.health();
                    json!({"pool": pool.names(), "cached": h["cached"], "preparing": h["preparing"], "deferred": h["deferred"], "lastDeferred": h["lastDeferred"]})
                }
                (Some(pool), None) => json!({"pool": pool.names()}),
                (None, _) => json!("none"),
            };
            (map.region.clone(), pool)
        })
        .collect();
    Value::Object(hierarchy)
}
