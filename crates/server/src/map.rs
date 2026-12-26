//! One region's map as the server holds it: the graph, its snapping and
//! crossing indexes, its models and their estimates, and the searches every
//! endpoint runs on it.

use crate::{CrossingIndex, NO_WAY, NOT_NEAR, Problem, customizer, metric_key, mode_of, profiles, stopped, too_far, transit};
use serde_json::Value;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::coverage::Coverage;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::hierarchy::turn_table::{SharedForwardQuery, TurnTableRphastQuery};
use sidewinder_core::plan::{self, SNAP_M};
use sidewinder_core::route::{self, Route};
use sidewinder_core::search::{Search, SearchControl, SearchStopped, Snap, Tree};
use sidewinder_core::snap::Snapper;
use sidewinder_core::weight_cache::{self, WeightPool};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::Instant;

/// Minimum and maximum budgets for the isolated custom-profile `WeightPool`
/// when `weight_pool` is enabled (`1/8` of the built-in pool, clamped to
/// 16-64 MiB, and never exceeding half of a tiny test budget).
const CUSTOM_WEIGHT_MIN_PAGES: usize = 16 * (1 << 20) / weight_cache::PAGE_BYTES;
const CUSTOM_WEIGHT_MAX_PAGES: usize = 64 * (1 << 20) / weight_cache::PAGE_BYTES;

pub(crate) fn custom_weight_pool_pages(main_pages: usize) -> usize {
    if main_pages == 0 {
        return 0;
    }
    let min = CUSTOM_WEIGHT_MIN_PAGES.min((main_pages / 2).max(1));
    (main_pages / 8).clamp(min, CUSTOM_WEIGHT_MAX_PAGES)
}

/// Returns the bounded custom `WeightPool` paired with `pool`: maps in an
/// `App` that share one built-in `weight_pool` also share one isolated
/// `custom_weight_pool`, so the custom budget holds across every region.
fn custom_weight_pool_for(pool: &Arc<WeightPool>) -> Option<Arc<WeightPool>> {
    static SHARED: Mutex<Vec<(Weak<WeightPool>, Weak<WeightPool>)>> = Mutex::new(Vec::new());
    let mut table = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    table.retain(|(k, v)| k.strong_count() > 0 && v.strong_count() > 0);
    if let Some(existing) = table
        .iter()
        .find_map(|(k, v)| k.upgrade().filter(|k| Arc::ptr_eq(k, pool)).and_then(|_| v.upgrade()))
    {
        return Some(existing);
    }
    let custom = WeightPool::with_pages(custom_weight_pool_pages(pool.capacity()))?;
    table.push((Arc::downgrade(pool), Arc::downgrade(&custom)));
    Some(custom)
}

/// What a map is called when its build didn't name it and nothing else does
/// (`Map::new` alone, as in tests). `sidewinder serve` names such a map by its
/// file instead; every live map names its own.
pub const DEFAULT_REGION: &str = "north-america";

type MetricCell = Arc<OnceLock<Arc<Metric<'static>>>>;

/// One measured single-leg search result: `(cost, distance_m, duration_s)`.
pub(crate) type MeasuredLeg = (f32, f64, f64);

/// One region's map, and what serving it keeps: the graph, its snapping and
/// crossing indexes, its models, its landmarks, and where it has streets.
pub struct Map {
    /// A short, stable id: north-america, europe, ...
    pub(crate) region: String,
    pub(crate) g: &'static Graph,
    pub(crate) snapper: Snapper,
    pub(crate) crossings: CrossingIndex,
    /// Built-in models' metrics, kept for good: read under a shared lock.
    pub(crate) metrics: RwLock<HashMap<metric_key::Key, MetricCell>>,
    /// Custom profiles' metrics (custom preferences): a bounded cache, the
    /// least recently used forgotten first (`profiles::CUSTOM_METRICS`).
    pub(crate) custom: Arc<Mutex<profiles::Lru>>,
    pub(crate) searches: Mutex<Vec<Search>>,
    pub(crate) trees: Mutex<Vec<(Tree, Tree)>>,
    pub(crate) tt_matrices: Mutex<Vec<(SharedForwardQuery, TurnTableRphastQuery)>>,
    /// When the map's OpenStreetMap data is from, and when it was built, if the file says.
    pub(crate) osm_as_of: Value,
    pub(crate) built_at: Option<String>,
    /// Where the map has streets, its band over its region's borders included.
    pub(crate) coverage: Coverage,
    /// The region's own area, without the band: a leg that starts here (or
    /// failing that, ends here) is routed on this map first. None: the whole map.
    pub(crate) area: Option<Coverage>,
    /// The hierarchy and its profiles' weights: the estimate for a model they
    /// bound (`potential_for`).
    pub(crate) hierarchy: Option<Arc<Pool>>,
    /// Custom profiles' own weights (and optional `.tt` turn-tables), made on
    /// demand: None unless the region's customizer is on.
    pub(crate) cache: Option<Arc<customizer::Cache>>,
    /// Work out even plain bike weights as the search goes, for maps larger than RAM.
    pub(crate) lazy_weights: bool,
    /// Where lazy built-in models keep their weights as they're worked out:
    /// one pool for every map an `App` serves. None: kept nowhere.
    pub(crate) weight_pool: Option<Arc<WeightPool>>,
    /// Separate, bounded pool for custom profiles' lazy weights so custom
    /// traffic gets cross-query weight caching without ever touching or
    /// evicting built-in profiles' `weight_pool`. None when `weight_pool` is off.
    pub(crate) custom_weight_pool: Option<Arc<WeightPool>>,
    pub(crate) side_source: Option<Arc<dyn sidewinder_core::search::sides::Source>>,
    /// The sections every search reads, which `sidewinder pin` keeps in memory:
    /// `/v1/health` reports how much of them is resident.
    pub(crate) pinned_set: Vec<&'static [u8]>,
    /// Private streets for riders: routes and snaps on this map may use
    /// them (`rider_ends::rule`: a map with the facts and landmarks for them).
    pub(crate) rider_ends: bool,
    /// The region's timetable (`--transit`), linked to this map.
    pub(crate) transit: Option<Arc<transit::Transit>>,
    /// Shared runtime telemetry (page faults and turn-table outcomes).
    pub(crate) telemetry: Arc<crate::telemetry::Telemetry>,
}

impl Map {
    pub fn new(g: &'static Graph) -> Map {
        let started = Instant::now();
        let crossings = CrossingIndex::from_graph(g);
        eprintln!(
            "crossings: {:?} entries (streets, bridges, lights), {} bytes, stops {} bytes, {:.1} ms",
            crossings.entries(),
            crossings.bytes(),
            crossings.stop_bytes(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        Self::indexed(g, crossings)
    }

    pub(crate) fn indexed(g: &'static Graph, crossings: CrossingIndex) -> Map {
        if g.car_roads {
            let started = Instant::now();
            crossings.prepare_ramps(g);
            let (entries, bytes) = crossings.ramp_grid_stats();
            eprintln!(
                "ramp crossings: {entries} entries, {bytes} bytes, {:.1} ms",
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        let meta = g.meta();
        Map {
            region: meta["region"].as_str().unwrap_or(DEFAULT_REGION).to_string(),
            g,
            snapper: Snapper::new(g),
            crossings,
            metrics: RwLock::new(HashMap::new()),
            custom: Arc::new(Mutex::new(profiles::Lru::default())),
            searches: Mutex::new(Vec::new()),
            trees: Mutex::new(Vec::new()),
            tt_matrices: Mutex::new(Vec::new()),
            osm_as_of: meta["osm_as_of"].clone(),
            built_at: meta["built_at_unix"].as_i64().map(graph::iso8601),
            coverage: Coverage::from_graph(g),
            area: (!g.area.is_empty()).then(|| Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, g.area)),
            hierarchy: None,
            cache: None,
            lazy_weights: false,
            weight_pool: None,
            custom_weight_pool: None,
            side_source: None,
            pinned_set: Vec::new(),
            rider_ends: false,
            transit: None,
            telemetry: Arc::new(crate::telemetry::Telemetry::default()),
        }
    }

    /// The region's timetable, served behind `--transit`.
    pub fn with_transit(mut self, t: transit::Transit) -> Map {
        self.transit = Some(Arc::new(t));
        self
    }

    pub fn has_transit(&self) -> bool {
        self.transit.is_some()
    }

    /// Private streets for riders on this map, when enabled.
    pub fn with_rider_ends(mut self, on: bool) -> Map {
        self.rider_ends = on;
        self
    }

    /// The model with every private street open, for placing a route's
    /// points: a point inside a gate snaps to its street.
    pub(crate) fn opened(&self, m: &Metric<'static>) -> Option<Metric<'static>> {
        (self.rider_ends && !m.is_car()).then(|| m.with_rider_view(sidewinder_core::rider_ends::View::everywhere()))
    }

    /// A route's point, snapped as `/v1/route` and `/v1/snap` place it.
    pub(crate) fn snap_point(&self, m: &Metric<'static>, p: [f64; 2]) -> Result<Snap, Problem> {
        self.snap_point_heading(m, p, None)
    }

    /// A route's point, snapped with an optional compass heading filter.
    pub(crate) fn snap_point_heading(&self, m: &Metric<'static>, p: [f64; 2], heading: Option<sidewinder_core::snap::HeadingFilter>) -> Result<Snap, Problem> {
        let opened = self.opened(m);
        let snap_m = opened.as_ref().unwrap_or(m);
        self.snapper
            .snap_with_heading(self.g, snap_m, p, SNAP_M, heading)
            .ok_or_else(|| Problem::new(422, "not_near", NOT_NEAR))
    }

    /// A leg's model: with private streets open in its ends' areas.
    pub(crate) fn leg_metric(&self, m: &Arc<Metric<'static>>, a: &Snap, b: &Snap) -> Arc<Metric<'static>> {
        match sidewinder_core::rider_ends::View::for_leg(m, a.edge, b.edge) {
            Some(view) if self.rider_ends => Arc::new(m.with_rider_view(view)),
            _ => m.clone(),
        }
    }

    /// Optional per-side sidewalk evidence. No source means unknown facts.
    pub fn with_side_source(mut self, source: Arc<dyn sidewinder_core::search::sides::Source>) -> Map {
        self.side_source = Some(source);
        self.metrics.get_mut().unwrap_or_else(PoisonError::into_inner).clear();
        self
    }

    /// The map's search sections, for health to say how much is in memory.
    pub fn with_pinned_set(mut self, sections: Vec<&'static [u8]>) -> Map {
        self.pinned_set = sections;
        self
    }

    /// The map's hierarchy and its profiles' weights (`hierarchy::Pool::load`):
    /// a model they bound searches under their potential, exactly. A pool
    /// without profile weights is no hierarchy (turn-table sidecars are
    /// additive beside `SWWGHT04` weights).
    pub fn with_hierarchy(mut self, pool: Option<Arc<Pool>>) -> Map {
        self.hierarchy = pool.filter(|p| !p.profiles.is_empty());
        self.metrics.get_mut().unwrap_or_else(PoisonError::into_inner).clear();
        let retired = self.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(retired);
        self
    }

    pub fn hierarchy(&self) -> Option<&Arc<Pool>> {
        self.hierarchy.as_ref()
    }

    /// The hierarchy's estimate for a model on this map: the weights
    /// customized for the model's own key, or the mode that bounds it
    /// best, divided and with a weight a metre added
    /// (`hierarchy::Pool::potential_for`). None without a hierarchy, for a
    /// model none bounds, or one with a negative turn price; such a model
    /// keeps its landmarks.
    ///
    /// A custom profile is also bounded by the profiles customized for this
    /// map on demand (`customizer`), its own among them once made.
    pub fn potential_for(&self, p: &Params) -> Option<sidewinder_core::hierarchy::Estimate> {
        self.potentials_for(p).map(|(primary, _)| primary)
    }

    /// `potential_for`, together with an optional second certified lower bound
    /// for loose custom profiles (`hierarchy::Pool::potentials_among`).
    pub fn potentials_for(&self, p: &Params) -> Option<(sidewinder_core::hierarchy::Estimate, Option<sidewinder_core::hierarchy::Estimate>)> {
        let pool = self.hierarchy.as_ref()?;
        match &self.cache {
            Some(cache) if p.custom => {
                let cached = cache.profiles();
                let all: Vec<_> = pool.profiles.iter().chain(cached.iter().map(|x| &**x)).collect();
                Pool::potentials_among(self.g, p, &all)
            }
            _ => pool.potentials_for(self.g, p),
        }
    }

    /// Exact turn-table CCH for `p` on this map, when loaded.
    pub fn turn_table_for(&self, p: &Params) -> Option<Arc<sidewinder_core::hierarchy::TurnTable>> {
        self.hierarchy.as_ref()?.turn_table_for(self.g, p)
    }

    /// Dominating turn-table CCH for exact zero-touch optimality certification
    /// when `p` has no exact turn-table of its own.
    pub fn certifying_turn_table_for(&self, p: &Params) -> Option<(Arc<sidewinder_core::hierarchy::TurnTable>, Params)> {
        self.hierarchy.as_ref()?.certifying_turn_table_for(self.g, p)
    }

    /// Whether `p` has a prebuilt static turn-table CCH sidecar beside `.hier`.
    pub fn has_static_turn_table(&self, p: &Params) -> bool {
        self.hierarchy.as_ref().is_some_and(|h| h.has_static_turn_table(self.g, p))
    }

    /// Symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`)
    /// admissible for `p` on this map, when loaded.
    pub fn dist_potential_for(&self, p: &Params) -> Option<Arc<sidewinder_core::hierarchy::distance::DistancePotentials>> {
        self.hierarchy.as_ref()?.distance_for(p)
    }

    /// Whether a drive's leg over `car::LEG_MAX_M` may be searched here:
    /// the map's hierarchy carries the car's weights, so the car (and its
    /// styles, which never price below it) has an exact estimate at any
    /// distance, and the leg runs under the usual limits
    /// (`search::MAX_SETTLED` a search, `car::REQUEST_WORK` a drive). Not
    /// on a map without a hierarchy, or whose pool has no car.
    pub fn drives_far(&self, p: &Params) -> bool {
        p.is_car() && self.hierarchy.as_ref().is_some_and(|pool| pool.profiles.iter().any(|x| x.params.is_car())) && self.potential_for(p).is_some()
    }

    /// The region's customizer's cache, when it's on.
    pub fn cache(&self) -> Option<&Arc<customizer::Cache>> {
        self.cache.as_ref()
    }

    /// Which estimate each built-in model's long legs get on this map, for
    /// the start-up line and internal health: its hierarchy profile (`hierarchy
    /// own`, or another's divided by λ, with a weight a metre where it adds
    /// one), its tiles or landmarks where it keeps them, or `straight line`
    /// where it has none of these (e.g., a map without landmarks, or a
    /// model nothing here bounds). Read from the metric the model gets
    /// (`metric`), so it says what the search uses.
    pub fn estimate(&self) -> String {
        // Legacy profile label keys kept stable for `/v1/health` consumers.
        let mut asked: Vec<(&str, Params)> = [
            ("calm", "safer"),
            ("direct", "direct"),
            ("wander", "explore"),
            ("alleycat", "scofflaw"),
            ("walk-direct", "walk-direct"),
            ("walk-chill", "walk-chill"),
            ("walk-explore", "walk-explore"),
        ]
        .into_iter()
        .filter_map(|(v, model)| Params::builtin(model, None).ok().map(|p| (v, p)))
        .collect();
        if !self.g.car_ways.is_empty()
            && let Ok(p) = Params::builtin("car", None)
        {
            asked.push(("car", p));
        }
        asked
            .iter()
            .map(|(v, asked)| {
                let p = self.model(asked);
                // As `metric` makes it, without working out its weights.
                let m = Metric::lazy(self.g, p.clone()).with_potential(self.potential_for(&p));
                let name = |e: &sidewinder_core::hierarchy::Estimate| {
                    self.hierarchy
                        .as_ref()
                        .and_then(|h| h.profiles.iter().find(|x| e.potentials.references(&x.potentials)))
                        .map_or("?", |x| x.name.as_str())
                };
                match &m.potential {
                    Some(e) if e.is_blended() => format!("{v} hierarchy {} blend", name(e)),
                    Some(e) if e.divide == 1.0 && e.per_m == 0.0 => format!("{v} hierarchy own"),
                    Some(e) if e.per_m == 0.0 => format!("{v} hierarchy {} / {:.3}", name(e), e.divide),
                    Some(e) => format!("{v} hierarchy {} / {:.3} + {:.4}/m", name(e), e.divide, e.per_m),
                    None => format!("{v} straight line"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Keep no graph-sized bike weight caches, including during warm-up:
    /// weights are worked out as searches go, and kept in a bounded pool
    /// (`weight_cache::DEFAULT_MB`, unless `with_weight_pool` gives another).
    pub fn with_lazy_weights(mut self) -> Map {
        self.lazy_weights = true;
        if self.weight_pool.is_none() {
            self.weight_pool = WeightPool::with_mb(weight_cache::DEFAULT_MB);
        }
        self.custom_weight_pool = self.weight_pool.as_ref().and_then(custom_weight_pool_for);
        self.metrics.get_mut().unwrap_or_else(PoisonError::into_inner).clear();
        let retired = self.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(retired);
        self
    }

    /// Keep lazy models' weights in this pool (None: nowhere), as
    /// `App::with_weight_cache_mb` shares one among its maps.
    pub fn with_weight_pool(mut self, pool: Option<Arc<WeightPool>>) -> Map {
        self.custom_weight_pool = pool.as_ref().and_then(custom_weight_pool_for);
        self.weight_pool = pool;
        self.metrics.get_mut().unwrap_or_else(PoisonError::into_inner).clear();
        let retired = self.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(retired);
        self
    }

    /// The pool this map's lazy models keep their weights in.
    pub fn weight_pool(&self) -> Option<&Arc<WeightPool>> {
        self.weight_pool.as_ref()
    }

    /// The separate bounded pool custom profiles keep their lazy weights in.
    pub fn custom_weight_pool(&self) -> Option<&Arc<WeightPool>> {
        self.custom_weight_pool.as_ref()
    }

    /// The region's id, where the file doesn't carry one.
    pub fn with_region(mut self, id: &str) -> Map {
        self.region = id.to_string();
        self
    }

    /// The region's own area, without the band over its borders.
    pub fn with_area(mut self, area: Coverage) -> Map {
        self.area = Some(area);
        self
    }

    /// Where the map has streets, when it's known better than its junctions say.
    pub fn with_coverage(mut self, coverage: Coverage) -> Map {
        self.coverage = coverage;
        self
    }

    /// The map as an answer's `meta.maps` lists it: its region, when it was
    /// built and when its OpenStreetMap data is from.
    pub fn stamp(&self) -> Value {
        serde_json::json!({"region": self.region, "builtAt": self.built_at, "osmAsOf": self.osm_as_of})
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn graph(&self) -> &'static Graph {
        self.g
    }

    /// Whether the map has streets at a point.
    pub(crate) fn holds(&self, p: [f64; 2]) -> bool {
        self.coverage.contains(p)
    }

    /// Whether a point is in the region's own area.
    pub(crate) fn owns(&self, p: [f64; 2]) -> bool {
        self.area.as_ref().unwrap_or(&self.coverage).contains(p)
    }

    /// The model a request gets on this map.
    pub fn model(&self, p: &Params) -> Params {
        p.clone()
    }

    /// The model for these parameters on this map, worked out once and kept.
    pub(crate) fn metric(&self, p: &Params) -> Arc<Metric<'static>> {
        if p.custom {
            return self.custom_metric(p);
        }
        // The request's parameters key their model (the same ones, the same
        // model), so a metric already kept is found without copying them.
        let found = self
            .metrics
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(p as &dyn metric_key::Keyed)
            .cloned();
        let cell = found.unwrap_or_else(|| {
            self.metrics
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(metric_key::Key::of(p))
                .or_default()
                .clone()
        });
        cell.get_or_init(|| {
            let p = &self.model(p);
            // Plain bike profiles keep their weights unless lazy weights were requested.
            let plain = !self.lazy_weights && !p.is_car() && !p.foot && !p.new_rider && !p.cargo && !p.prefer_alleys && p.hills == "any";
            let m = if plain {
                Metric::cached(self.g, p.clone())
            } else {
                Metric::lazy(self.g, p.clone())
            };
            let turn_table = self.turn_table_for(p);
            let cert_turn_table = if turn_table.is_none() { self.certifying_turn_table_for(p) } else { None };
            let mut m = m
                .with_potential(self.potential_for(p))
                .with_turn_table(turn_table)
                .with_certifying_turn_table(cert_turn_table)
                .with_dist_potential(self.dist_potential_for(p));
            if let Some(pool) = &self.weight_pool {
                m = m.with_weight_pool(pool);
            }
            m.side_source = self.side_source.clone();
            Arc::new(m)
        })
        .clone()
    }

    /// Look up `p`'s cached metric without inserting on miss, bumping LRU
    /// recency, or touching customizer `.w` files.
    pub(crate) fn peek_metric(&self, p: &Params) -> Option<Arc<Metric<'static>>> {
        if p.custom {
            self.custom.lock().unwrap_or_else(PoisonError::into_inner).peek(p)
        } else {
            self.metrics
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .get(p as &dyn metric_key::Keyed)
                .and_then(|cell| cell.get().cloned())
        }
    }

    pub(crate) fn snap(&self, m: &Metric, p: [f64; 2]) -> Result<Snap, Problem> {
        self.snapper.snap(self.g, m, p, SNAP_M).ok_or_else(|| Problem::new(422, "not_near", NOT_NEAR))
    }

    // Trim outside the lock, including stopped/cancelled requests. A region's
    // idle pool must not retain the high-water state of a long request.
    pub(crate) fn return_search(&self, mut search: Search) {
        search.trim();
        self.searches.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(search);
    }

    pub(crate) fn return_trees(&self, mut fwd: Tree, mut bwd: Tree) {
        fwd.trim();
        bwd.trim();
        self.trees.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((fwd, bwd));
    }

    pub(crate) fn return_tt_matrix(&self, mut shared: SharedForwardQuery, mut rphast: TurnTableRphastQuery) {
        sidewinder_core::hierarchy::turn_table::trim_pair(&mut shared, &mut rphast);
        self.tt_matrices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((shared, rphast));
    }

    /// Generates up to `config.count` distinct alternative routes from `a` to `b`
    /// under `m`, reusing pooled `Search` and `(Tree, Tree)` workspaces,
    /// enforcing `orig_p`'s detour cap (`detour_limit_m` if Direct already ran),
    /// and sharing `control`'s work budget.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_alternatives(
        &self,
        m: &Metric<'static>,
        orig_p: &Params,
        detour_limit_m: Option<f64>,
        a: &Snap,
        b: &Snap,
        primary: &Route,
        config: sidewinder_core::alternatives::Config,
        control: &SearchControl,
    ) -> Result<sidewinder_core::alternatives::AlternativesResult, Problem> {
        let mut search = self
            .searches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(self.g));
        let (mut fwd, mut bwd) = self
            .trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(self.g), Tree::new(self.g)));
        let detour = sidewinder_core::alternatives::DetourPolicy {
            detour_cap: orig_p.detour_cap,
            detour_extra_m: orig_p.detour_extra_m,
            limit_m: detour_limit_m,
            direct_metric: (orig_p.detour_cap > 0.0 && detour_limit_m.is_none()).then(|| {
                Box::new(|p: Params| {
                    if self.lazy_weights && !p.custom {
                        return Metric::clone(&self.metric(&p)).with_overlay_from(m);
                    }
                    let potentials = self.potentials_for(&p);
                    let turn_table = self.turn_table_for(&p);
                    let cert_turn_table = if turn_table.is_none() { self.certifying_turn_table_for(&p) } else { None };
                    let dist_potential = self.dist_potential_for(&p);
                    let built = Metric::lazy(self.g, p)
                        .with_potentials(potentials)
                        .with_turn_table(turn_table)
                        .with_certifying_turn_table(cert_turn_table)
                        .with_dist_potential(dist_potential)
                        .with_overlay_from(m);
                    if built.p.custom {
                        self.touch_cached_handles(&built);
                    }
                    built
                }) as Box<dyn Fn(Params) -> Metric<'static> + '_>
            }),
        };
        let res = sidewinder_core::alternatives::find_alternatives(self.g, m, a, b, primary, config, detour, control, &mut search, &mut fwd, &mut bwd);
        self.return_search(search);
        self.return_trees(fwd, bwd);
        res.map_err(stopped)
    }

    /// Runs a single-leg search and returns `(Option<(cost, distance_m, duration_s)>, settled)`
    /// without assembling polyline geometry (`route::measure`). When
    /// `bypass_turn_tables` is true, goes directly to A* (used after a
    /// Turn-Table CCH via-ban fallback or for diagnostic A/B comparisons).
    pub(crate) fn search_measured(
        &self,
        m: &Metric,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
        bypass_turn_tables: bool,
    ) -> Result<(Option<MeasuredLeg>, usize), SearchStopped> {
        let mut search = self
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(self.g));
        search.control = control.clone();
        search.disable_turn_tables = bypass_turn_tables;
        if search.control.max_settled >= sidewinder_core::search::MAX_SETTLED {
            self.loose_leg_budget(&mut search.control, m, a, b);
        }
        let found = search.route(self.g, m, a, b);
        if !bypass_turn_tables {
            self.telemetry.record_turn_table(mode_of(&m.p), search.last_turn_table);
        }
        let gave_up = search.gave_up;
        let settled = search.settled;
        let stopped = search.stopped;
        search.disable_turn_tables = false;
        self.return_search(search);
        if control.is_cancelled() || stopped == Some(SearchStopped::Cancelled) {
            return Err(SearchStopped::Cancelled);
        }
        if found.is_none() && (gave_up || stopped == Some(SearchStopped::Exhausted) || control.work.exhausted()) {
            return Err(SearchStopped::Exhausted);
        }
        Ok((
            found.map(|f| {
                let (d, t) = route::measure(self.g, m, &f, a, b);
                (f.weight, d, t)
            }),
            settled,
        ))
    }

    /// On a map with a hierarchy, a long leg with no close estimate (none from
    /// the hierarchy, or one divided by more than `profiles::POTENTIAL_LAMBDA_MAX`)
    /// may settle `PREPARING_SETTLED`. Drives keep their own budget.
    pub(crate) fn loose_leg_budget(&self, control: &mut SearchControl, m: &Metric, a: &Snap, b: &Snap) {
        if self.hierarchy.is_some()
            && !m.is_car()
            && m.potential.as_ref().is_none_or(|e| e.looseness() > profiles::POTENTIAL_LAMBDA_MAX)
            && graph::haversine(a.point, b.point) >= f64::from(m.p.long_leg_m)
        {
            control.max_settled = control.max_settled.max(profiles::PREPARING_SETTLED);
        }
    }

    pub(crate) fn search(&self, m: &Metric, a: &Snap, b: &Snap, control: &SearchControl) -> Result<Route, Problem> {
        let mut search = self
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(self.g));
        search.control = control.clone();
        self.loose_leg_budget(&mut search.control, m, a, b);
        let found = search.route(self.g, m, a, b);
        self.telemetry.record_turn_table(mode_of(&m.p), search.last_turn_table);
        let gave_up = search.gave_up;
        self.return_search(search);
        if control.is_cancelled() {
            return Err(stopped(SearchStopped::Cancelled));
        }
        if found.is_none() && control.work.exhausted() {
            return Err(Problem::new(422, "search_exhausted", too_far(mode_of(&m.p))));
        }
        match found {
            Some(found) => Ok(route::assemble(self.g, m, &found, a, b)),
            None if gave_up => Err(Problem::new(422, "search_exhausted", too_far(mode_of(&m.p)))),
            None => Err(Problem::new(422, "no_route", NO_WAY)),
        }
    }

    /// A leg under the model's detour cap (`plan::capped`), with the metric
    /// its route was found under.
    pub(crate) fn search_capped_controlled(
        &self,
        m: &Arc<Metric<'static>>,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
    ) -> Result<(Route, Arc<Metric<'static>>), Problem> {
        self.search_capped_with(m, a, b, control, None, usize::MAX).0
    }

    /// `search_capped_controlled`, past a leg's pass-by points where it has
    /// them (`plan::capped_with`, every search past the same points),
    /// each search settling at most `most` too; and how the searches went
    /// (`Ladder`).
    pub(crate) fn search_capped_with(
        &self,
        m: &Arc<Metric<'static>>,
        a: &Snap,
        b: &Snap,
        control: &SearchControl,
        passes: Option<&sidewinder_core::pass::Passes>,
        most: usize,
    ) -> (Result<(Route, Arc<Metric<'static>>), Problem>, Ladder) {
        let mut search = self
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(self.g));
        search.control = control.clone();
        self.loose_leg_budget(&mut search.control, m, a, b);
        search.control.max_settled = search.control.max_settled.min(most);
        // Each retry, and Direct's reference, gets the estimate its own
        // model has on this map: the hierarchy's where it bounds it. On a
        // map with lazy weights a built-in one is the map's own metric, and
        // so shares its kept weights: a leg's rungs are a few of
        // `plan::DETOUR_STEPS` over its own model's, so few are ever made.
        let metric_for = |p: Params| {
            if self.lazy_weights && !p.custom {
                return Arc::new(Metric::clone(&self.metric(&p)).with_overlay_from(m));
            }
            let potentials = self.potentials_for(&p);
            let turn_table = self.turn_table_for(&p);
            let cert_turn_table = if turn_table.is_none() { self.certifying_turn_table_for(&p) } else { None };
            let dist_potential = self.dist_potential_for(&p);
            let built = Metric::lazy(self.g, p)
                .with_potentials(potentials)
                .with_turn_table(turn_table)
                .with_certifying_turn_table(cert_turn_table)
                .with_dist_potential(dist_potential)
                .with_overlay_from(m);
            if built.p.custom {
                self.touch_cached_handles(&built);
            }
            Arc::new(built)
        };
        let biggest = std::cell::Cell::new(0);
        // The model's own first search's work, whether it found a way, ran
        // out or was cancelled (`Ladder::first`).
        let first = std::cell::Cell::new(None);
        let (found, detour_limit_m) = if passes.is_none() {
            match plan::capped_single_with_limit(&mut search, self.g, m, a, b, metric_for, |s, m| {
                let found = s.route(self.g, m, a, b);
                self.telemetry.record_turn_table(mode_of(&m.p), s.last_turn_table);
                biggest.set(biggest.get().max(s.settled));
                if first.get().is_none() {
                    first.set(Some(s.settled));
                }
                found
            }) {
                Some((r, rm, lim)) => (Some((r, rm)), lim),
                None => (None, None),
            }
        } else {
            (
                plan::capped_with(&mut search, self.g, m, a, b, metric_for, |s, m| {
                    let found = s.route_passing(self.g, m, a, b, passes.unwrap());
                    biggest.set(biggest.get().max(s.settled));
                    if first.get().is_none() {
                        first.set(Some(s.settled));
                    }
                    found
                }),
                None,
            )
        };
        let gave_up = search.gave_up;
        let ladder = Ladder {
            reached: search.stages_reached,
            biggest: biggest.get(),
            first: first.get().unwrap_or(0),
            detour_limit_m,
        };
        self.return_search(search);
        let result = (|| {
            if control.is_cancelled() {
                return Err(stopped(SearchStopped::Cancelled));
            }
            if found.is_none() && control.work.exhausted() {
                return Err(Problem::new(422, "search_exhausted", too_far(mode_of(&m.p))));
            }
            match found {
                Some((route, retry)) => Ok((route, retry.unwrap_or_else(|| m.clone()))),
                None if gave_up => Err(Problem::new(422, "search_exhausted", too_far(mode_of(&m.p)))),
                None => Err(Problem::new(422, "no_route", NO_WAY)),
            }
        })();
        (result, ladder)
    }
}

/// How a leg's searches past its pass-by points went (`Map::search_capped_with`).
pub(crate) struct Ladder {
    /// How many of the points the model's search got past
    /// (`Search::stages_reached`): when it found no route, the next is the
    /// first none could pass.
    pub(crate) reached: usize,
    /// The most any one search of the detour cap's ladder settled.
    pub(crate) biggest: usize,
    /// What the model's own first search settled, before Direct's
    /// reference and any retry, as far as it got (it may have run out or
    /// been cancelled): the work its own long-trip weights would spare.
    pub(crate) first: usize,
    /// `plan::detour_limit(orig_p, direct_distance)` when Direct's reference
    /// route was evaluated during a single-leg capped search.
    pub(crate) detour_limit_m: Option<f64>,
}
