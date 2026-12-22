//! Custom profiles on the server: their metrics, kept in a bounded cache per
//! map; how each profile's long legs are bounded (`estimate`);
//! `POST /v1/profiles/prepare`; and health's `modes`.

use super::*;
use crate::admission::before_search;
use crate::metric_key;
use axum::Extension;
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::graph;
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::preferences::{self, Preferences};
use std::sync::PoisonError;

/// Custom profiles' metrics kept per map. A lazy metric is its parameters
/// and a few shared handles (its signal bits are the map's), about 2 KB
/// with its key, and it's made again in microseconds; the cache only spares
/// the choice of estimate. 256 a map is about half a megabyte on each.
pub const CUSTOM_METRICS: usize = 256;

/// A custom profile's long leg with no close estimate on its map (its λ
/// over `POTENTIAL_LAMBDA_MAX`, or none) may settle this many directions,
/// twice the usual: it can still answer `too_far` (its `estimate` says `none`
/// or `preparing`).
pub const PREPARING_SETTLED: usize = 16_000_000;

/// The most a shared estimate is divided by and still counted close.
pub const POTENTIAL_LAMBDA_MAX: f32 = 3.0;

/// The least recently used custom metrics are forgotten first.
#[derive(Default)]
pub struct Lru {
    entries: HashMap<metric_key::Key, (Arc<Metric<'static>>, u64)>,
    tick: u64,
    /// Bumped on every `take()` invalidation so a slow lock-free miss build
    /// that started before an invalidation never inserts stale estimates after.
    generation: u64,
}

impl Lru {
    /// Look up `p`, bumping its recency tick on hit.
    pub fn get(&mut self, p: &Params) -> Option<Arc<Metric<'static>>> {
        if let Some((m, used)) = self.entries.get_mut(p as &dyn metric_key::Keyed) {
            self.tick += 1;
            *used = self.tick;
            return Some(m.clone());
        }
        None
    }

    /// Look up `p` without bumping its recency tick or mutating the cache.
    pub fn peek(&self, p: &Params) -> Option<Arc<Metric<'static>>> {
        self.entries.get(p as &dyn metric_key::Keyed).map(|(m, _)| m.clone())
    }

    /// Current invalidation generation (bumped by `take`).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Insert `m` for `p` unless another thread beat us to it; returns
    /// `(winner, retired)` where `retired` is either the evicted oldest entry
    /// or the losing duplicate `m`, to be dropped outside the mutex.
    pub fn insert_or_get(&mut self, p: &Params, m: Arc<Metric<'static>>) -> (Arc<Metric<'static>>, Option<Arc<Metric<'static>>>) {
        self.tick += 1;
        let tick = self.tick;
        if let Some((existing, used)) = self.entries.get_mut(p as &dyn metric_key::Keyed) {
            *used = tick;
            return (existing.clone(), Some(m));
        }
        let evicted = if self.entries.len() >= CUSTOM_METRICS
            && let Some(oldest) = self.entries.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest).map(|(old, _)| old)
        } else {
            None
        };
        self.entries.insert(metric_key::Key::of(p), (m.clone(), tick));
        (m, evicted)
    }

    /// The metric kept for `p`, or `make`'s, kept.
    pub fn get_or_make(&mut self, p: &Params, make: impl FnOnce() -> Arc<Metric<'static>>) -> Arc<Metric<'static>> {
        if let Some(m) = self.get(p) {
            return m;
        }
        let m = make();
        let (winner, _evicted) = self.insert_or_get(p, m);
        winner
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Detach under the mutex; the worker drops the retired metrics outside it.
    pub fn take(&mut self) -> Self {
        let entries = std::mem::take(&mut self.entries);
        self.tick = 0;
        self.generation = self.generation.wrapping_add(1);
        Self {
            entries,
            tick: 0,
            generation: 0,
        }
    }
}

impl Map {
    /// A custom profile's metric on this map, from the bounded cache.
    /// Expensive miss construction (`Metric::lazy`, `potentials_for`,
    /// `turn_table_for`) runs outside `self.custom.lock()`, and evicted or
    /// superseded metrics are dropped outside the lock too.
    pub(super) fn custom_metric(&self, p: &Params) -> Arc<Metric<'static>> {
        let generation = {
            let mut lru = self.custom.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(m) = lru.get(p) {
                drop(lru);
                self.touch_cached_handles(&m);
                return m;
            }
            lru.generation()
        };
        let mut built = Metric::lazy(self.g, p.clone())
            .with_potentials(self.potentials_for(p))
            .with_turn_table(self.turn_table_for(p))
            .with_dist_potential(self.dist_potential_for(p));
        if let Some(pool) = &self.custom_weight_pool {
            built = built.with_weight_pool(pool);
        }
        built.side_source = self.side_source.clone();
        let built = Arc::new(built);
        let (m, retired) = {
            let mut lru = self.custom.lock().unwrap_or_else(PoisonError::into_inner);
            if lru.generation() == generation {
                lru.insert_or_get(p, built)
            } else {
                // Cache was invalidated while building: serve this request
                // without reinserting a potentially stale estimate.
                (built, None)
            }
        };
        drop(retired);
        self.touch_cached_handles(&m);
        m
    }

    /// A cached profile searched under, as its own or as a bound (or via a
    /// hot-loaded `.tt` sidecar), is evicted last and protected by `IN_USE` /
    /// `TT_IN_USE`; touch the secondary bound first so the primary bound stays
    /// strictly most-recently-used when both come from the cache.
    fn touch_cached_handles(&self, m: &Metric<'static>) {
        if let Some(cache) = &self.cache {
            if let Some(e2) = &m.secondary_potential {
                cache.touch(&e2.potentials);
            }
            if let Some(e) = &m.potential {
                cache.touch(&e.potentials);
            }
            if let Some(tt) = &m.turn_table {
                cache.touch_tt(tt);
            }
        }
    }

    /// Custom metrics kept now (tests).
    pub fn custom_metrics(&self) -> usize {
        self.custom.lock().unwrap_or_else(PoisonError::into_inner).len()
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
        self.estimate_of_mode(p, false)
    }

    fn estimate_of_mode(&self, p: &Params, read_only: bool) -> &'static str {
        match self.bound_of_mode(p, read_only) {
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
        self.bound_of_mode(p, false)
    }

    fn bound_of_mode(&self, p: &Params, read_only: bool) -> &'static str {
        let (divide, metric_params) = if read_only {
            match self.peek_metric(p) {
                Some(m) => (m.potential.as_ref().map(|e| e.divide), Some(m)),
                None => {
                    let model = self.model(p);
                    let divide = Metric::lazy(self.g, model.clone())
                        .with_potential(self.potential_for(&model))
                        .potential
                        .map(|e| e.divide);
                    (divide, None)
                }
            }
        } else {
            let m = self.metric(p);
            (m.potential.as_ref().map(|e| e.divide), Some(m))
        };
        let params = metric_params.as_deref().map_or(p, |m| &m.p);
        if let Some(divide) = divide {
            if self.hierarchy.as_ref().is_some_and(|h| own_key(h, self.g, params))
                || self.cache.as_ref().is_some_and(|c| c.has_profile(&weights_key(self.g, params), params))
            {
                return "own";
            }
            return if !p.custom || divide <= POTENTIAL_LAMBDA_MAX { "shared" } else { "preparing" };
        }
        if !p.custom { "none" } else { "preparing" }
    }

    /// Read-only `estimate_of`: reports `own` / `shared` / `preparing` / `none`
    /// without mutating `self.custom` or calling `cache.touch()`.
    pub fn peek_estimate_of(&self, p: &Params) -> &'static str {
        self.estimate_of_mode(p, true)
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
/// was costly enough to ask for its own weights: its first search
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
    /// Asks the region's customizer for `p`'s own weights, when it's on and
    /// `p` is a custom profile, whatever bounds it here now: whether they're
    /// cached, queued or being made now.
    pub fn prepare(&self, p: &Params) -> bool {
        self.prepare_with_origin(p, crate::customizer::Origin::Internal)
    }

    /// Like `prepare`, for a public key granted `Capability::CUSTOMIZE`:
    /// enqueues under `Origin::Public` isolation (public queue, hourly budget,
    /// and cache-eviction rules) and avoids mutating `self.custom` on a miss.
    pub(crate) fn prepare_public(&self, p: &Params) -> bool {
        self.prepare_with_origin(p, crate::customizer::Origin::Public)
    }

    fn prepare_with_origin(&self, p: &Params, origin: crate::customizer::Origin) -> bool {
        let Some(cache) = &self.cache else { return false };
        let read_only = origin == crate::customizer::Origin::Public;
        if !p.custom || (read_only && !cache.public_enabled()) || (p.is_car() && self.g.car_ways.is_empty()) {
            return false;
        }
        match self.bound_of_mode(p, read_only) {
            "own" => true,
            // A custom profile's metric is its own parameters (`metric`).
            // Wide: nothing bounds it within λ 3, and it comes first.
            "preparing" => cache.request_with_origin(&weights_key(self.g, p), p, false, origin),
            // Mild: bounded within λ 3 meanwhile; it yields to wide ones.
            _ => cache.request_with_origin(&weights_key(self.g, p), p, true, origin),
        }
    }

    /// Records a qualifying public hit for custom profile `p` on this map.
    /// Once rolling hits within `customizer::PUBLIC_HIT_WINDOW` reach
    /// `public_hits`, enqueues a public customization job.
    pub fn record_public_hit(&self, p: &Params) -> bool {
        let Some(cache) = &self.cache else { return false };
        if !p.custom || !cache.public_enabled() || (p.is_car() && self.g.car_ways.is_empty()) {
            return false;
        }
        match self.bound_of(p) {
            "own" => true,
            "preparing" => cache.record_public_hit(&weights_key(self.g, p), p, false),
            _ => cache.record_public_hit(&weights_key(self.g, p), p, true),
        }
    }

    /// Requests a custom turn-table CCH sidecar (`.tt`) on this map under
    /// `Origin::Internal`.
    pub fn prepare_tt(&self, p: &Params) -> crate::customizer::TtRequestOutcome {
        self.prepare_tt_with_origin(p, crate::customizer::Origin::Internal)
    }

    /// Requests a custom turn-table CCH sidecar (`.tt`) on this map under
    /// `Origin::Public` isolation (never mutates `self.custom`).
    pub(crate) fn prepare_tt_public(&self, p: &Params) -> crate::customizer::TtRequestOutcome {
        self.prepare_tt_with_origin(p, crate::customizer::Origin::Public)
    }

    fn prepare_tt_with_origin(&self, p: &Params, origin: crate::customizer::Origin) -> crate::customizer::TtRequestOutcome {
        if self.has_static_turn_table(p) {
            return crate::customizer::TtRequestOutcome::Ready;
        }
        if !p.custom {
            return crate::customizer::TtRequestOutcome::Refused(crate::customizer::TtRefusal::NotCustom);
        }
        let Some(cache) = &self.cache else {
            return crate::customizer::TtRequestOutcome::Disabled(if self.tt_no_down {
                crate::customizer::TtDisabledReason::NoDownTopology
            } else {
                crate::customizer::TtDisabledReason::CustomTtDisabled
            });
        };
        if p.is_car() && self.g.car_ways.is_empty() {
            return crate::customizer::TtRequestOutcome::Disabled(crate::customizer::TtDisabledReason::CustomTtDisabled);
        }
        cache.request_tt_with_origin(p, origin)
    }

    /// Opt-in automatic `.tt` promotion on route/matrix hits (`tt_auto_hits` /
    /// `tt_public_auto_hits`). Pure no-op when disabled (the default).
    pub fn record_tt_auto_hit(&self, p: &Params, origin: crate::customizer::Origin) -> bool {
        if !p.custom || (p.is_car() && self.g.car_ways.is_empty()) {
            return false;
        }
        let Some(cache) = &self.cache else { return false };
        cache.record_tt_auto_hit(p, origin)
    }

    /// `p`'s estimate as prepare answers it: `estimate_of`, but `preparing`
    /// while its own weights are queued or being made, even where its long
    /// legs are bounded within λ 3 meanwhile (which routes still say as
    /// `shared`).
    pub fn prepare_estimate(&self, p: &Params) -> &'static str {
        self.prepare_estimate_mode(p, false)
    }

    /// Read-only `prepare_estimate`: like `prepare_estimate`, without inserting
    /// `p` into `self.custom` or touching customizer `.w` files.
    pub fn peek_prepare_estimate(&self, p: &Params) -> &'static str {
        self.prepare_estimate_mode(p, true)
    }

    fn prepare_estimate_mode(&self, p: &Params, read_only: bool) -> &'static str {
        match self.estimate_of_mode(p, read_only) {
            "shared" if p.custom && self.cache.as_ref().is_some_and(|c| c.preparing_profile(&weights_key(self.g, p), p)) => "preparing",
            e => e,
        }
    }
}

/// How `grant` may ask the on-demand customizer to build weights: internal keys
/// use internal isolation, public keys granted `Capability::CUSTOMIZE` use
/// public isolation when the customizer has public promotion enabled, and all
/// other callers stay read-only (`Off`).
pub(crate) fn customize_access(app: &App, grant: &crate::gates::Grant) -> crate::customizer::CustomizeAccess {
    match grant.access {
        crate::clients::Access::Internal => crate::customizer::CustomizeAccess::Internal,
        crate::clients::Access::Public => {
            let enabled = app.customizer.as_ref().is_some_and(|r| r.public_enabled());
            let allowed = grant
                .identity
                .as_ref()
                .is_some_and(|who| app.keys.refuse(who, &[crate::gates::Capability::CUSTOMIZE]).is_none());
            if enabled && allowed {
                crate::customizer::CustomizeAccess::Public
            } else {
                crate::customizer::CustomizeAccess::Off
            }
        }
    }
}

/// Access decision for `POST /v1/profiles/prepare {"turnTable": true}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TtAccess {
    Internal,
    Public,
    /// Caller may inspect whether a `.tt` is already `"ready"`, but cannot enqueue
    /// new builds (refused with the inner reason). Never mutates `Map::custom`.
    ReadOnly(crate::customizer::TtRefusal),
}

pub(crate) fn customize_tt_access(app: &App, grant: &crate::gates::Grant) -> TtAccess {
    match grant.access {
        crate::clients::Access::Internal => TtAccess::Internal,
        crate::clients::Access::Public => {
            let allowed = grant
                .identity
                .as_ref()
                .is_some_and(|who| app.keys.refuse(who, &[crate::gates::Capability::CUSTOMIZE]).is_none());
            if !allowed {
                return TtAccess::ReadOnly(crate::customizer::TtRefusal::NotInPlan);
            }
            let enabled = app.customizer.as_ref().is_some_and(|r| r.tt_public_enabled());
            if enabled {
                TtAccess::Public
            } else {
                TtAccess::ReadOnly(crate::customizer::TtRefusal::PublicDisabled)
            }
        }
    }
}

/// Fast access check for opt-in `.tt` auto-promotion on `/v1/route` and `/v1/matrix`.
/// Returns `Off` immediately when `tt_auto_hits == 0` / `tt_public_auto_hits == 0`.
pub(crate) fn customize_tt_auto_access(app: &App, grant: &crate::gates::Grant) -> crate::customizer::CustomizeAccess {
    let Some(runner) = &app.customizer else {
        return crate::customizer::CustomizeAccess::Off;
    };
    match grant.access {
        crate::clients::Access::Internal => {
            if runner.tt_auto_threshold(crate::customizer::Origin::Internal) > 0 {
                crate::customizer::CustomizeAccess::Internal
            } else {
                crate::customizer::CustomizeAccess::Off
            }
        }
        crate::clients::Access::Public => {
            if runner.tt_auto_threshold(crate::customizer::Origin::Public) == 0 {
                return crate::customizer::CustomizeAccess::Off;
            }
            let allowed = grant
                .identity
                .as_ref()
                .is_some_and(|who| app.keys.refuse(who, &[crate::gates::Capability::CUSTOMIZE]).is_none());
            if allowed {
                crate::customizer::CustomizeAccess::Public
            } else {
                crate::customizer::CustomizeAccess::Off
            }
        }
    }
}

/// Evaluates the `"turnTable"` response object for `POST /v1/profiles/prepare`
/// when `turnTable: true`.
fn evaluate_prepare_tt(worker: &App, p: &Params, region_filter: Option<&str>, tt_access: TtAccess) -> Value {
    use crate::customizer::{TtDisabledReason, TtRefusal, TtRequestOutcome};
    // 1. Profile eligibility always runs before region/quota checks.
    if let Err(reason) = sidewinder_core::hierarchy::turn_table::check_eligible(p) {
        return json!({
            "status": "ineligible",
            "reason": reason.code(),
            "message": reason.message(),
        });
    }
    let target_maps: Vec<&Map> = worker
        .maps
        .iter()
        .filter(|m| region_filter.is_none_or(|r| m.region == r) && (!p.is_car() || !m.g.car_ways.is_empty()))
        .collect();
    if target_maps.is_empty() {
        return json!({
            "status": "disabled",
            "reason": TtDisabledReason::CustomTtDisabled.code(),
            "message": TtDisabledReason::CustomTtDisabled.message(),
        });
    }

    // 2. Built-in profiles (`!p.custom`): ready if prebuilt static `.tt` is loaded,
    //    refused (`not_custom`) if `.tt` customizer is on, else disabled.
    if !p.custom {
        if target_maps.iter().all(|m| m.has_static_turn_table(p)) {
            let regions: serde_json::Map<String, Value> = target_maps.iter().map(|m| (m.region.clone(), json!("ready"))).collect();
            return json!({
                "status": "ready",
                "regions": Value::Object(regions),
            });
        }
        let any_enabled = target_maps
            .iter()
            .any(|m| m.cache.as_ref().is_some_and(|c| c.tt_files() > 0) || m.has_static_turn_table(p));
        if !any_enabled {
            let reason = if target_maps.iter().any(|m| m.tt_no_down) {
                TtDisabledReason::NoDownTopology
            } else {
                TtDisabledReason::CustomTtDisabled
            };
            return json!({
                "status": "disabled",
                "reason": reason.code(),
                "message": reason.message(),
            });
        }
        let regions: serde_json::Map<String, Value> = target_maps
            .iter()
            .filter(|m| m.cache.as_ref().is_some_and(|c| c.tt_files() > 0) || m.has_static_turn_table(p))
            .map(|m| {
                let st = if m.has_static_turn_table(p) { "ready" } else { "refused" };
                (m.region.clone(), json!(st))
            })
            .collect();
        return json!({
            "status": "refused",
            "reason": TtRefusal::NotCustom.code(),
            "message": TtRefusal::NotCustom.message(),
            "regions": Value::Object(regions),
        });
    }

    // 3. Custom profiles (`p.custom == true`): evaluate every target region that
    //    has custom `.tt` enabled (or a static `.tt`).
    let tt_on: Vec<&Map> = target_maps
        .iter()
        .copied()
        .filter(|m| m.cache.as_ref().is_some_and(|c| c.tt_files() > 0) || m.has_static_turn_table(p))
        .collect();
    if tt_on.is_empty() {
        let reason = if target_maps.iter().any(|m| m.tt_no_down) {
            TtDisabledReason::NoDownTopology
        } else {
            TtDisabledReason::CustomTtDisabled
        };
        return json!({
            "status": "disabled",
            "reason": reason.code(),
            "message": reason.message(),
        });
    }

    let mut regions = serde_json::Map::with_capacity(tt_on.len());
    let mut worst: Option<TtRequestOutcome> = None;
    for m in tt_on {
        let outcome = match tt_access {
            TtAccess::Internal => m.prepare_tt(p),
            TtAccess::Public => m.prepare_tt_public(p),
            TtAccess::ReadOnly(refusal) => {
                if m.has_static_turn_table(p) || m.cache.as_ref().is_some_and(|c| c.has_tt_profile(p)) {
                    TtRequestOutcome::Ready
                } else {
                    TtRequestOutcome::Refused(refusal)
                }
            }
        };
        regions.insert(m.region.clone(), json!(outcome.status_str()));
        if worst.is_none_or(|cur| outcome.rank() > cur.rank()) {
            worst = Some(outcome);
        }
    }
    let worst = worst.expect("tt_on is non-empty");
    let mut out = json!({
        "status": worst.status_str(),
        "regions": Value::Object(regions),
    });
    if let Some((code, msg)) = worst.reason_and_message() {
        out["reason"] = json!(code);
        out["message"] = json!(msg);
    }
    out
}

/// `POST /v1/profiles/prepare`: queues background customization for a custom
/// profile in every region whose customizer is on (or in `region` when given),
/// whatever bounds its long legs today. Answers 202 immediately with the
/// profile's id, its scalar `estimate`, and (when `turnTable: true`) an
/// additive `turnTable` readiness object.
pub(super) async fn prepare_handler(
    State(app): State<Arc<App>>,
    Extension(grant): Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (Prepare, Vec<crate::gates::Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let mut resolved = street::of(&body.street).clone();
    if resolved.mode == "car" {
        match crate::gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    if body.sides == Some(true) && !resolved.params.foot {
        return answer(Err(Problem::bad("Sides is a walking setting.")));
    }
    if let Some(sides) = body.sides {
        resolved.params.sides = sides;
    }
    if let Some(ref r) = body.region
        && !app.maps.iter().any(|m| m.region == *r)
    {
        return answer(Err(Problem::bad(format!("There's no region called {}.", street::sanitize_field(r)))));
    }
    let access = customize_access(&app, &grant);
    let tt_access = customize_tt_access(&app, &grant);
    let turn_table = body.turn_table;
    let region_filter = body.region.clone();
    let what = street::log_line("prepare", &resolved, 1);
    let started = Instant::now();
    let worker = app.clone();
    let out = before_search(move || {
        let p = &resolved.params;
        let on: Vec<&Map> = worker
            .maps
            .iter()
            .filter(|m| region_filter.as_deref().is_none_or(|r| m.region == r) && m.cache.is_some() && (!p.is_car() || !m.g.car_ways.is_empty()))
            .collect();
        let estimate = on
            .iter()
            .map(|m| match access {
                crate::customizer::CustomizeAccess::Internal => {
                    m.prepare(p);
                    m.prepare_estimate(p)
                }
                crate::customizer::CustomizeAccess::Public => {
                    m.prepare_public(p);
                    m.peek_prepare_estimate(p)
                }
                crate::customizer::CustomizeAccess::Off => m.peek_prepare_estimate(p),
            })
            .max_by_key(|e| street::estimate_rank(e))
            .unwrap_or("none");
        let mut response = json!({
            "id": resolved.echo()["id"].clone(),
            "estimate": estimate,
            "meta": worker.meta(started, None, &[]),
        });
        if turn_table {
            response["turnTable"] = evaluate_prepare_tt(&worker, p, region_filter.as_deref(), tt_access);
        }
        response
    })
    .await
    .ok_or_else(|| Problem::new(500, "internal", "Couldn't prepare that profile. Try again in a moment."));
    let ms = (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    match &out {
        Ok(v) if turn_table => eprintln!("{what}: {} (tt={}) in {ms} ms", v["estimate"], v["turnTable"]["status"]),
        Ok(v) => eprintln!("{what}: {} in {ms} ms", v["estimate"]),
        Err(p) => eprintln!("{what}: {} {} in {ms} ms", p.status, p.code),
    }
    let ok = out.is_ok();
    let mut response = answer(out);
    if ok {
        *response.status_mut() = StatusCode::ACCEPTED;
    }
    response
}

/// A prepare request: street choice plus optional turn-table acceleration,
/// walking-sides override, and target region filter.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Prepare {
    /// Request an exact Turn-Table CCH sidecar (`.tt`) in addition to scalar
    /// hierarchy weights (`.w`). Defaults to `false` (unchanged behavior).
    #[serde(default)]
    pub turn_table: bool,
    /// Optional walking-sides override, matching `RouteBody` and `MatrixBody`.
    #[serde(default)]
    pub sides: Option<bool>,
    /// Optional target region id (e.g. `"north-america"` or `"europe"`).
    #[serde(default)]
    pub region: Option<String>,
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
/// its new one: `vibrant`, then `lively`.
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
        let m = preferences::Mode::from_name(mode).expect("known mode");
        let names = Preferences::none(m).names();
        let mut takes = json!({});
        for &(id, model, label) in ids {
            let Ok(base) = Params::builtin(model, None) else { continue };
            let took: Vec<&str> = names
                .iter()
                .copied()
                .filter(|n| Preferences::none(m).with_step(n, preferences::STEPS).apply(&base, label).is_ok())
                .collect();
            takes[id] = json!(with_old_names(&took));
        }
        let renamed: serde_json::Map<String, Value> = preferences::OLD_NAMES
            .iter()
            .filter(|(_, now)| names.contains(now))
            .map(|(old, now)| (old.to_string(), json!(now)))
            .collect();
        out[mode] = json!({"profiles": profiles, "preferences": with_old_names(names), "takes": takes, "renamed": renamed});
    }
    out
}

/// Each map's long-trip pool by region; where its customizer is on, with the
/// profiles `cached` and `preparing` now. Internal health only: an operator's
/// view (a client's is `profile.estimate`).
pub(super) fn hierarchy(app: &App) -> Value {
    let hierarchy: serde_json::Map<String, Value> = app
        .maps
        .iter()
        .map(|map| {
            let pool = match (&map.hierarchy, &map.cache) {
                (Some(pool), Some(cache)) => {
                    let h = cache.health();
                    let mut obj = json!({
                        "pool": pool.names(),
                        "cached": h["cached"],
                        "preparing": h["preparing"],
                        "deferred": h["deferred"],
                        "lastDeferred": h["lastDeferred"],
                    });
                    if cache.tt_files() > 0 {
                        obj["turnTablesCached"] = json!(cache.tt_len());
                        obj["turnTablesPreparing"] = json!(cache.tt_preparing_count());
                    }
                    obj
                }
                (Some(pool), None) => json!({"pool": pool.names()}),
                (None, _) => json!("none"),
            };
            (map.region.clone(), pool)
        })
        .collect();
    Value::Object(hierarchy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{Network, at};
    use crate::town::{town, write_pool};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sidewinder_core::graph::Graph;
    use sidewinder_core::search::{SearchControl, Snap};
    use tower::ServiceExt;

    #[test]
    fn car_metric_stays_lazy() {
        let app = App::new(crate::test_util::fixture_graph());
        assert!(!app.maps[0].metric(&Params::builtin("car", None).unwrap()).is_cached());
    }

    #[tokio::test]
    async fn prepare_does_not_wait_on_routing_search_permits() {
        let app = Arc::new(App::new(crate::test_util::fixture_graph()).with_workers(1));
        let _all_workers_busy = app.hold_search_permits_for_test().await;
        let req = Request::post(crate::paths::PREPARE)
            .header("content-type", "application/json")
            .body(Body::from(json!({"mode": "bike", "profile": "safer", "preferences": {"parks": 2}}).to_string()))
            .unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), crate::router(app).oneshot(req))
            .await
            .expect("prepare must not wait for a routing worker permit")
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[test]
    fn hierarchy_selects_own_divided_or_straight_line_estimates() {
        let g = town();
        let dir = crate::test_util::Temp::new();
        let pool = write_pool(g, &dir.0, &["safer", "direct", "explore", "walk-direct"]);
        let with = App::of(Map::new(g).with_hierarchy(Some(pool)));
        let without = App::of(Map::new(g));
        let (a, b) = (at(g, 3, 0.4), at(g, 200, 0.6));
        let far = Snap {
            point: [a.point[0] + 0.5, a.point[1]],
            ..b
        };
        for (mode, profile, preferences, modifiers, own) in [
            ("bike", "safer", json!({}), json!({}), Some(true)),
            ("bike", "direct", json!({}), json!({}), Some(true)),
            ("bike", "explore", json!({}), json!({}), Some(true)),
            ("bike", "safer", json!({"hills": 0.2}), json!({"cargo": true}), Some(false)),
            ("bike", "scofflaw", json!({}), json!({}), None),
            ("walk", "direct", json!({}), json!({}), Some(true)),
            ("walk", "chill", json!({}), json!({}), None),
        ] {
            let p = crate::street::model(mode, profile, preferences, modifiers);
            let m = with.maps[0].metric(&p);
            let lambda = m.potential.as_ref().map(|e| e.divide);
            assert_eq!(lambda.map(|l| l == 1.0), own, "{mode} {profile}: λ {lambda:?}");
            assert!(without.maps[0].metric(&p).potential.is_none());
        }
        for (preferences, modifiers, more) in [(json!({}), json!({"cargo": true}), true), (json!({"hills": 0.2}), json!({}), false)] {
            let m = with.maps[0].metric(&crate::street::model("bike", "safer", preferences, modifiers));
            let e = m.potential.as_ref().expect("Safer's potential, divided");
            assert_eq!(e.divide > POTENTIAL_LAMBDA_MAX, more, "λ {}", e.divide);
            let mut control = SearchControl::default();
            let usual = control.max_settled;
            with.maps[0].loose_leg_budget(&mut control, &m, &a, &far);
            assert_eq!(control.max_settled, if more { PREPARING_SETTLED.max(usual) } else { usual });
        }
    }

    #[test]
    fn hierarchy_map_lifts_loose_long_legs_limit() {
        let g = town();
        let dir = crate::test_util::Temp::new();
        let pool = write_pool(g, &dir.0.join("pool"), &["safer", "direct", "explore", "walk-direct"]);
        let bare = App::of(Map::new(g).with_hierarchy(Some(pool)));
        let no_hier = App::of(Map::new(g));
        let (a, b) = (at(g, 3, 0.4), at(g, 200, 0.6));
        let tight = SearchControl {
            max_settled: 5,
            ..SearchControl::default()
        };
        for (profile, modifiers) in [("scofflaw", json!({})), ("safer", json!({"cargo": true}))] {
            for (app, lifted) in [(&bare, true), (&no_hier, false)] {
                let mut p = crate::street::model("bike", profile, json!({}), modifiers.clone());
                p.long_leg_m = 100.0;
                let map = &app.maps[0];
                let m = map.metric(&p);
                assert!(m.potential.as_ref().is_none_or(|e| e.divide > POTENTIAL_LAMBDA_MAX), "{profile}");
                let plain = map.search(&m, &a, &b, &tight);
                let capped = map.search_capped_controlled(&m, &a, &b, &tight);
                assert_eq!(plain.is_ok(), lifted, "{profile} lifted {lifted}");
                assert_eq!(capped.is_ok(), lifted, "{profile} lifted {lifted}");
                if let Err(e) = plain {
                    assert_eq!(e.code, "search_exhausted");
                }
            }
            let p = bare.builtin("bike", profile);
            let m = bare.maps[0].metric(&p);
            assert!(bare.maps[0].search(&m, &a, &b, &tight).is_err(), "{profile}, short");
        }
    }

    #[test]
    fn drives_far_requires_car_hierarchy() {
        let nodes: Vec<[i32; 2]> = (0..=20).map(|k| [k * 10_000, 0]).collect();
        let mut n = Network::new(&nodes);
        for k in 0..20 {
            n.edge(k, k + 1);
        }
        let mut g = n.build();
        g.car_ways = vec![
            sidewinder_core::car::CarWay {
                fwd: 80,
                bwd: 80,
                flags: 0,
                _pad: 0,
            };
            g.n_ways()
        ]
        .leak();
        let g: &'static Graph = Box::leak(Box::new(g));
        let dir = crate::test_util::Temp::new();
        let car = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.0.join("car"), &["car"]))));
        let bike = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.0.join("bike"), &["direct"]))));
        let bare = App::of(Map::new(g));
        let p = Params::builtin("car", None).unwrap();
        assert!(car.maps[0].drives_far(&p));
        assert!(!bike.maps[0].drives_far(&p) && !bare.maps[0].drives_far(&p));

        // A `.tt`-only pool (without SWWGHT04 weights) is refused by `Map::with_hierarchy`,
        // and a pool carrying bike SWWGHT04 + car `.tt` still refuses `drives_far`
        // so private-end or via-ban fallbacks never drop into unguided straight-line A*.
        let j = sidewinder_core::hierarchy::Junctions::of(g);
        let ord = sidewinder_core::hierarchy::junction_order(&j, &sidewinder_core::hierarchy::OrderParams { leaf: 2, ..Default::default() });
        let h = sidewinder_core::hierarchy::junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();

        let tt_only_dir = dir.0.join("tt-only");
        std::fs::create_dir_all(&tt_only_dir).unwrap();
        let tt_only_hier = tt_only_dir.join("test.swmap.hier");
        h.write(&tt_only_hier, &json!({ "graph": sidewinder_core::hierarchy::stamp_of(g) })).unwrap();
        let tp_car = sidewinder_core::hierarchy::turn_table::Profile::of(g, "car", &p).unwrap();
        let tc_car = sidewinder_core::hierarchy::turn_table::customize(g, &h, &down, &tp_car);
        sidewinder_core::hierarchy::turn_table::write(
            &sidewinder_core::hierarchy::turn_table::path_for(&tt_only_hier, &tp_car),
            g,
            &id,
            &tp_car,
            &tc_car,
            &json!({}),
        )
        .unwrap();
        let tt_only_pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&tt_only_hier, g).unwrap());
        assert!(tt_only_pool.profiles.is_empty() && !tt_only_pool.turn_tables.is_empty());
        let map_tt_only = Map::new(g).with_hierarchy(Some(tt_only_pool));
        assert!(map_tt_only.hierarchy().is_none(), "tt-only pool must not attach as hierarchy");
        assert!(!map_tt_only.drives_far(&p));

        // Add bike SWWGHT04 weights beside car `.tt` (still no car SWWGHT04):
        let p_bike = Params::builtin("direct", None).unwrap();
        let wp_bike = sidewinder_core::hierarchy::weights::Profile::of(g, "direct", &p_bike);
        let wc_bike = sidewinder_core::hierarchy::weights::customize(g, &h, &down, &wp_bike);
        sidewinder_core::hierarchy::weights::write(
            &sidewinder_core::hierarchy::weights::path_for(&tt_only_hier, &wp_bike),
            g,
            &id,
            &wp_bike,
            &wc_bike,
            &json!({}),
        )
        .unwrap();
        let mixed_pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&tt_only_hier, g).unwrap());
        assert!(!mixed_pool.profiles.is_empty() && !mixed_pool.turn_tables.is_empty());
        let map_mixed = Map::new(g).with_hierarchy(Some(mixed_pool));
        assert!(map_mixed.hierarchy().is_some());
        assert!(map_mixed.turn_table_for(&p).is_some());
        assert!(map_mixed.potential_for(&p).is_none());
        assert!(!map_mixed.drives_far(&p), "drives_far must require car SWWGHT04 potential");
    }

    #[test]
    fn custom_weight_pool_is_isolated_bounded_under_flood_and_respects_budget() {
        let g = crate::test_util::fixture_graph();
        // Disabled without lazy weights or when weight cache is 0 MiB.
        assert!(Map::new(g).custom_weight_pool().is_none());
        assert!(App::new(g).with_lazy_weights().with_weight_cache_mb(0).maps[0].custom_weight_pool().is_none());

        // Multi-map App shares one custom_weight_pool distinct from weight_pool.
        let both = App::of(Map::new(g).with_region("a").with_lazy_weights()).with_map(Map::new(g).with_region("b").with_lazy_weights());
        let main_a = both.maps[0].weight_pool().unwrap();
        let custom_a = both.maps[0].custom_weight_pool().unwrap();
        let custom_b = both.maps[1].custom_weight_pool().unwrap();
        assert!(Arc::ptr_eq(custom_a, custom_b), "multi-map App shares one custom WeightPool");
        assert!(!Arc::ptr_eq(main_a, custom_a), "custom WeightPool is isolated from built-in pool");
        assert_eq!(
            custom_a.capacity(),
            crate::map::custom_weight_pool_pages(main_a.capacity()),
            "default 384 MiB pool yields 48 MiB (1536 pages) custom pool"
        );

        // Tight budget flood test: > CUSTOM_METRICS unique custom profiles never
        // exceed custom pool capacity and never touch or evict built-in weight_pool.
        let app = App::new(g).with_lazy_weights().with_weight_cache_mb(1);
        let map = &app.maps[0];
        let main_pool = map.weight_pool().unwrap();
        let custom_pool = map.custom_weight_pool().unwrap();
        assert_eq!(main_pool.capacity(), 32);
        assert_eq!(custom_pool.capacity(), 16);

        let builtin = Params::builtin("safer", None).unwrap();
        let bm = map.metric(&builtin);
        for de in 0..(g.n_edges() as u32 * 2).min(64) {
            let _ = bm.weight(de);
        }
        let main_pages_before = main_pool.pages();
        assert!(main_pages_before > 0);

        let mut base = Params::builtin("safer", None).unwrap();
        base.custom = true;
        for i in 0..(CUSTOM_METRICS + 120) {
            let mut p = base.clone();
            p.park_factor = 1.0 + (i as f32) * 0.01;
            let cm = map.metric(&p);
            assert!(cm.is_paged(), "custom metric attaches isolated WeightPool");
            for de in 0..(g.n_edges() as u32 * 2).min(64) {
                let _ = cm.weight(de);
            }
            assert!(custom_pool.pages() <= custom_pool.capacity());
            assert!(map.custom_metrics() <= CUSTOM_METRICS);
        }
        assert!(custom_pool.pages() > 0 && custom_pool.pages() <= custom_pool.capacity());
        assert_eq!(
            main_pool.pages(),
            main_pages_before,
            "custom profile flood must never touch or evict built-in weight_pool"
        );
        assert_eq!(map.custom_metrics(), CUSTOM_METRICS);
    }

    #[test]
    fn custom_metric_concurrent_misses_deduplicate_and_respect_take_invalidation() {
        let g = town();
        let dir = crate::test_util::Temp::new();
        let pool = write_pool(g, &dir.0, &["safer", "direct"]);
        let map = Arc::new(Map::new(g).with_lazy_weights().with_hierarchy(Some(pool)));
        let p = crate::street::model("bike", "safer", json!({"parks": 1.8}), json!({}));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let metrics: Vec<Arc<Metric<'static>>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let map = map.clone();
                    let p = p.clone();
                    let barrier = barrier.clone();
                    s.spawn(move || {
                        barrier.wait();
                        map.metric(&p)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(map.custom_metrics(), 1);
        for m in &metrics[1..] {
            assert!(Arc::ptr_eq(&metrics[0], m), "concurrent misses must deduplicate to one Arc<Metric>");
        }

        // `Lru::take()` bumps generation so an in-flight miss from before `take()`
        // cannot poison the fresh cache.
        let mut lru = Lru::default();
        let gen0 = lru.generation();
        let _retired = lru.take();
        assert_ne!(lru.generation(), gen0);
        assert!(lru.is_empty());
    }

    #[test]
    fn map_attaches_dist_potential_with_scope_enforcement() {
        let g = town();
        let dir = crate::test_util::Temp::new();
        let _ = write_pool(g, &dir.0, &["safer", "direct"]);
        let hier = dir.0.join("town.swmap.hier");
        let loaded = sidewinder_core::hierarchy::load(&hier, g).unwrap();
        let dc = sidewinder_core::hierarchy::distance::customize(
            g,
            &loaded.hierarchy,
            loaded.down.as_ref().unwrap(),
            sidewinder_core::hierarchy::distance::Scope::Rider,
        );
        sidewinder_core::hierarchy::distance::write(&sidewinder_core::hierarchy::distance::path_for(&hier), g, loaded.id(), &dc, &json!({})).unwrap();
        let pool = Arc::new(Pool::load(&hier, g).unwrap());
        assert!(pool.distance.is_some());
        let map = Map::new(g).with_hierarchy(Some(pool));

        let p_builtin = Params::builtin("safer", None).unwrap();
        assert!(map.metric(&p_builtin).dist_potential.is_some());

        let p_custom = crate::street::model("bike", "safer", json!({"parks": 1.8, "detour": 0.25}), json!({}));
        assert!(map.metric(&p_custom).dist_potential.is_some());

        let p_car = Params::builtin("car", None).unwrap();
        assert!(
            map.metric(&p_car).dist_potential.is_none(),
            "rider-scoped distance hierarchy must never attach to car metrics"
        );
    }

    #[tokio::test]
    async fn public_prepare_enforces_street_gates_and_never_populates_custom_lru() {
        struct GatedKeys {
            inner: Arc<crate::clients::ClientKeys>,
            refused: HashMap<String, Vec<crate::gates::Capability>>,
        }

        impl crate::admission::Keys for GatedKeys {
            fn identify(&self, key: &crate::admission::Presented) -> crate::admission::Who {
                self.inner.identify(key)
            }
            fn open(&self) -> bool {
                self.inner.open()
            }
            fn refuse(&self, who: &crate::clients::Identity, uses: &[crate::gates::Capability]) -> Option<crate::admission::Refusal> {
                let denied = self.refused.get(&who.id)?;
                uses.iter().find(|c| denied.contains(c)).map(|&capability| crate::admission::Refusal {
                    capability,
                    name: capability.0.to_string(),
                })
            }
        }

        let g = town();
        let dir = crate::test_util::Temp::new();
        let pool = write_pool(g, &dir.0.join("pool"), &["safer", "direct"]);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let region = map.region().to_string();
        let settings = crate::customizer::Settings {
            dir: dir.0.join("potentials"),
            files: [(region, 4)].into_iter().collect(),
            keep_free: 0,
            threads: 1,
            per_hour: 6,
            lock_file: None,
            memory_margin: 0,
            after_settled: crate::customizer::AFTER_SETTLED,
            public_hits: 0,
            public_per_hour: None,
            ..crate::customizer::Settings::default()
        };
        let mut store = crate::clients::Store::defaults();
        for (id, key) in [("pub-ok", "pub-ok-key"), ("no-prefs", "no-prefs-key"), ("no-mods", "no-mods-key")] {
            store.add(id.into(), id.into(), "standard".into()).unwrap();
            store.add_hash(id, crate::clients::hash(key)).unwrap();
        }
        store.write(&dir.store()).unwrap();

        let mut app = App::of(map).with_clients(dir.store()).unwrap().with_customizer(&settings).unwrap();
        let inner = app.client_keys().clone();
        let refused = HashMap::from([
            ("no-prefs".to_string(), vec![crate::gates::Capability::PREFERENCES]),
            ("no-mods".to_string(), vec![crate::gates::Capability::MODIFIERS]),
        ]);
        app = app.with_key_source(Arc::new(GatedKeys { inner, refused }));
        let app = Arc::new(app);
        let r = crate::router(app.clone());

        let send = |key: &str, body: Value| {
            let r = r.clone();
            let key = key.to_string();
            async move {
                let req = Request::post(crate::paths::PREPARE)
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {key}"))
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let res = r.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        // Public key with allowed preferences: read-only estimate without mutating Map::custom LRU.
        assert_eq!(app.maps[0].custom_metrics(), 0);
        for step in [1.5, 2.0, 2.5, 5.0] {
            let (status, out) = send("pub-ok-key", json!({"profile": "safer", "preferences": {"parks": step}})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{out}");
            assert!(matches!(out["estimate"].as_str(), Some("shared" | "none")), "{out}");
        }
        assert_eq!(app.maps[0].custom_metrics(), 0, "!may prepare must never insert into Map::custom");

        // PREFERENCES gate enforced on /v1/profiles/prepare.
        let (status, out) = send("no-prefs-key", json!({"profile": "safer", "preferences": {"parks": 2}})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
        assert_eq!(out["code"], "not_in_plan");
        assert_eq!(out["feature"], "preferences");
        assert_eq!(app.maps[0].custom_metrics(), 0);

        // MODIFIERS gate enforced on /v1/profiles/prepare.
        let (status, out) = send("no-mods-key", json!({"profile": "safer", "modifiers": {"cargo": true}})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
        assert_eq!(out["code"], "not_in_plan");
        assert_eq!(out["feature"], "modifiers");
        assert_eq!(app.maps[0].custom_metrics(), 0);

        // Without preferences/modifiers, gated keys still get 202 for built-in profiles.
        let (status, out) = send("no-prefs-key", json!({"profile": "safer"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{out}");
        assert_eq!(out["estimate"], "own");
    }
}
