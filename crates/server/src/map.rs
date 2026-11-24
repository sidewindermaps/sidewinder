//! One region's map as the server holds it: the graph, its snapping and
//! crossing indexes, its models and their estimates, and the searches every
//! endpoint runs on it.

use crate::{CrossingIndex, NO_WAY, NOT_NEAR, Problem, customizer, mode_of, profiles, stopped, too_far, transit};
use serde_json::Value;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::coverage::Coverage;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::landmarks::{self, Landmarks};
use sidewinder_core::plan::{self, SNAP_M};
use sidewinder_core::route::{self, Route};
use sidewinder_core::search::{Search, SearchControl, SearchStopped, Snap, Tree};
use sidewinder_core::snap::Snapper;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Choose the same per-map model for serving and warming its landmarks.
/// Compatible weaker continental bounds still keep an old map on old Calm.
pub fn model_for_landmarks(p: &Params, sets: &[Arc<Landmarks>], tiles: &[Arc<sidewinder_core::landmark_tiles::Catalog>]) -> Params {
    if !p.protected_as_cycleway || (sets.is_empty() && tiles.is_empty()) {
        return p.clone();
    }
    let fits = |q: &Params| sidewinder_core::landmark_tiles::pick(tiles, q).is_some() || landmarks::pick(sets, q).is_some();
    let older = Params {
        protected_as_cycleway: false,
        ..p.clone()
    };
    if !fits(p) && fits(&older) { older } else { p.clone() }
}

/// What a map is called when its build didn't name it and nothing else does
/// (`Map::new` alone, as in tests). `sidewinder serve` names such a map by its
/// file instead; every live map names its own.
pub const DEFAULT_REGION: &str = "north-america";

type MetricCell = Arc<OnceLock<Arc<Metric<'static>>>>;

/// One region's map, and what serving it keeps: the graph, its snapping and
/// crossing indexes, its models, its landmarks, and where it has streets.
pub struct Map {
    /// A short, stable id: north-america, europe, ... (docs/WORLD.md).
    pub(crate) region: String,
    pub(crate) g: &'static Graph,
    pub(crate) snapper: Snapper,
    pub(crate) crossings: CrossingIndex,
    pub(crate) metrics: Mutex<HashMap<String, MetricCell>>,
    /// Custom profiles' metrics (v2's preferences, #84): a bounded cache, the
    /// least recently used forgotten first (`profiles::CUSTOM_METRICS`).
    pub(crate) custom: Arc<Mutex<profiles::Lru>>,
    pub(crate) searches: Mutex<Vec<Search>>,
    pub(crate) trees: Mutex<Vec<(Tree, Tree)>>,
    /// When the map's OpenStreetMap data is from, and when it was built, if the file says.
    pub(crate) osm_as_of: Value,
    pub(crate) built_at: Option<String>,
    /// Where the map has streets, its band over its region's borders included.
    pub(crate) coverage: Coverage,
    /// The region's own area, without the band: a leg that starts here (or
    /// failing that, ends here) is routed on this map first. None: the whole map.
    pub(crate) area: Option<Coverage>,
    /// Landmarks for long trips, a set per profile (`sidewinder landmarks`).
    pub(crate) landmarks: Vec<Arc<Landmarks>>,
    /// Regional landmarks (L03), for the models they were worked out for.
    pub(crate) tiles: Vec<Arc<sidewinder_core::landmark_tiles::Catalog>>,
    /// The hierarchy and its profiles' weights (#87): the estimate for a
    /// model they bound, in place of landmarks (`potential_for`).
    pub(crate) hierarchy: Option<Arc<Pool>>,
    /// Custom profiles' own weights, made on demand (#87, milestone 6):
    /// None unless the region's customizer is on.
    pub(crate) cache: Option<Arc<customizer::Cache>>,
    /// Work out even plain bike weights as the search goes, for maps larger than RAM.
    pub(crate) lazy_weights: bool,
    pub(crate) side_source: Option<Arc<dyn sidewinder_core::search::sides::Source>>,
    /// The sections every search reads, which `sidewinder pin` keeps in memory:
    /// health says how much of them is (docs/SERVER.md, "Memory").
    pub(crate) pinned_set: Vec<&'static [u8]>,
    /// Private streets for riders (#92): routes and snaps on this map may use
    /// them (`rider_ends::rule`: a map with the facts and landmarks for them).
    pub(crate) rider_ends: bool,
    /// The region's timetable (`--transit`, #98), linked to this map.
    pub(crate) transit: Option<Arc<transit::Transit>>,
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
            metrics: Mutex::new(HashMap::new()),
            custom: Arc::new(Mutex::new(profiles::Lru::default())),
            searches: Mutex::new(Vec::new()),
            trees: Mutex::new(Vec::new()),
            osm_as_of: meta["osm_as_of"].clone(),
            built_at: meta["built_at_unix"].as_i64().map(graph::iso8601),
            coverage: Coverage::from_graph(g),
            area: (!g.area.is_empty()).then(|| Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, g.area)),
            landmarks: Vec::new(),
            tiles: Vec::new(),
            hierarchy: None,
            cache: None,
            lazy_weights: false,
            side_source: None,
            pinned_set: Vec::new(),
            rider_ends: false,
            transit: None,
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

    /// Private streets for riders on this map (#92), when `on` and the map
    /// has their facts. Only where its landmarks were worked out for them.
    pub fn with_rider_ends(mut self, on: bool) -> Map {
        self.rider_ends = on && self.g.rider_ends;
        self
    }

    /// The model with every private street open, for placing a route's
    /// points (#92): a point inside a gate snaps to its street.
    pub(crate) fn opened(&self, m: &Metric<'static>) -> Option<Metric<'static>> {
        (self.rider_ends && !m.is_car()).then(|| m.with_rider_view(sidewinder_core::rider_ends::View::everywhere()))
    }

    /// A route's point, snapped as `/v1/route` and `/v1/snap` place it.
    pub(crate) fn snap_point(&self, m: &Metric<'static>, p: [f64; 2]) -> Result<Snap, Problem> {
        let opened = self.opened(m);
        self.snap(opened.as_ref().unwrap_or(m), p)
    }

    /// A leg's model: with private streets open in its ends' areas (#92).
    pub(crate) fn leg_metric(&self, m: &Arc<Metric<'static>>, a: &Snap, b: &Snap) -> Arc<Metric<'static>> {
        match sidewinder_core::rider_ends::View::for_leg(m, a.edge, b.edge) {
            Some(view) if self.rider_ends => Arc::new(m.with_rider_view(view)),
            _ => m.clone(),
        }
    }

    /// Optional per-side sidewalk evidence. No source means unknown facts.
    pub fn with_side_source(mut self, source: Arc<dyn sidewinder_core::search::sides::Source>) -> Map {
        self.side_source = Some(source);
        self.metrics.get_mut().unwrap().clear();
        self
    }

    /// The map's search sections, for health to say how much is in memory.
    pub fn with_pinned_set(mut self, sections: Vec<&'static [u8]>) -> Map {
        self.pinned_set = sections;
        self
    }

    /// Long trips use these, for the profiles they were worked out for.
    pub fn with_landmarks(mut self, sets: Vec<Arc<Landmarks>>) -> Map {
        self.landmarks = sets;
        self
    }

    /// Regional landmarks (L03), for the models they were worked out for.
    pub fn with_tiles(mut self, catalogs: Vec<Arc<sidewinder_core::landmark_tiles::Catalog>>) -> Map {
        self.tiles = catalogs;
        self
    }

    /// The map's hierarchy and its profiles' weights (#87,
    /// `hierarchy::Pool::load`): a model they bound searches under their
    /// potential, exactly, instead of landmarks. A pool without profiles is
    /// no hierarchy.
    pub fn with_hierarchy(mut self, pool: Option<Arc<Pool>>) -> Map {
        self.hierarchy = pool.filter(|p| !p.profiles.is_empty());
        self.metrics.get_mut().unwrap().clear();
        let retired = self.custom.lock().unwrap().take();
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
        let pool = self.hierarchy.as_ref()?;
        match &self.cache {
            Some(cache) if p.custom => {
                let cached = cache.profiles();
                let all: Vec<_> = pool.profiles.iter().chain(cached.iter().map(|x| &**x)).collect();
                Pool::potential_among(self.g, p, &all)
            }
            _ => pool.potential_for(self.g, p),
        }
    }

    /// Whether a drive's leg over `car::LEG_MAX_M` may be searched here
    /// (#87 7f, #91): the map's hierarchy carries the car's weights, so the
    /// car (and its styles, which never price below it) has an exact
    /// estimate at any distance, and the leg runs under the usual limits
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
    /// where it has none of these (#87, 7b: a map without landmarks, or a
    /// model nothing here bounds). Read from the metric the model gets
    /// (`metric`), so it says what the search uses.
    pub fn estimate(&self) -> String {
        // The labels are the operator's (deploy/landmarks.py reads them).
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
                let m = Metric::lazy(self.g, p.clone())
                    .with_landmarks(&self.landmarks)
                    .with_tiles(&self.tiles)
                    .with_potential(self.potential_for(&p));
                let name = |e: &sidewinder_core::hierarchy::Estimate| {
                    self.hierarchy
                        .as_ref()
                        .and_then(|h| h.profiles.iter().find(|x| Arc::ptr_eq(&x.potentials, &e.potentials)))
                        .map_or("?", |x| x.name.as_str())
                };
                match (&m.potential, &m.tiles, &m.alt) {
                    (Some(e), _, _) if e.divide == 1.0 && e.per_m == 0.0 => format!("{v} hierarchy own"),
                    (Some(e), _, _) if e.per_m == 0.0 => format!("{v} hierarchy {} / {:.3}", name(e), e.divide),
                    (Some(e), _, _) => format!("{v} hierarchy {} / {:.3} + {:.4}/m", name(e), e.divide, e.per_m),
                    (None, Some((c, _)), _) => format!("{v} tiles ({})", c.tables().len()),
                    (None, None, Some(_)) => format!("{v} landmarks {}", landmarks::fit(&self.landmarks, &p)),
                    (None, None, None) => format!("{v} straight line"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Keep no graph-sized bike weight caches, including during warm-up.
    pub fn with_lazy_weights(mut self) -> Map {
        self.lazy_weights = true;
        self.metrics.get_mut().unwrap().clear();
        let retired = self.custom.lock().unwrap().take();
        drop(retired);
        self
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

    /// The model a request gets on this map: Calm follows its landmarks. A map
    /// whose landmarks were worked out for the Calm from before protected
    /// lanes were priced apart from traffic (#45: built by an older binary,
    /// stamped weights 3) answers with that Calm until it's rebuilt, so Calm's
    /// long trips never run without landmarks while regions are rebuilt one by
    /// one. The newer binary's weights for that Calm on such a map are its old
    /// ones or dearer, so the old bound still holds (`landmarks::load_all`).
    /// With a hierarchy whose weights bound the model, the model is served
    /// as it is (#87): only landmarks keep an older Calm.
    pub fn model(&self, p: &Params) -> Params {
        let m = model_for_landmarks(p, &self.landmarks, &self.tiles);
        if m.protected_as_cycleway != p.protected_as_cycleway && self.potential_for(p).is_some() {
            return p.clone();
        }
        m
    }

    /// The model for these parameters on this map, worked out once and kept.
    pub(crate) fn metric(&self, p: &Params) -> Arc<Metric<'static>> {
        if p.custom {
            return self.custom_metric(p);
        }
        let p = &self.model(p);
        let key = serde_json::to_string(p).unwrap_or_default();
        let cell = self.metrics.lock().unwrap().entry(key).or_default().clone();
        cell.get_or_init(|| {
            // Plain bike profiles keep their weights unless lazy weights were requested.
            let plain = !self.lazy_weights && !p.is_car() && !p.foot && !p.new_rider && !p.cargo && !p.prefer_alleys && p.hills == "any";
            let m = if plain {
                Metric::cached(self.g, p.clone())
            } else {
                Metric::lazy(self.g, p.clone())
            };
            let mut m = m.with_landmarks(&self.landmarks).with_tiles(&self.tiles).with_potential(self.potential_for(p));
            m.side_source = self.side_source.clone();
            Arc::new(m)
        })
        .clone()
    }

    pub(crate) fn snap(&self, m: &Metric, p: [f64; 2]) -> Result<Snap, Problem> {
        self.snapper.snap(self.g, m, p, SNAP_M).ok_or_else(|| Problem::new(422, "not_near", NOT_NEAR))
    }

    // Trim outside the lock, including stopped/cancelled requests. A region's
    // idle pool must not retain the high-water state of a long request.
    pub(crate) fn return_search(&self, mut search: Search) {
        search.trim();
        self.searches.lock().unwrap().push(search);
    }

    pub(crate) fn return_trees(&self, mut fwd: Tree, mut bwd: Tree) {
        fwd.trim();
        bwd.trim();
        self.trees.lock().unwrap().push((fwd, bwd));
    }

    /// On a map without landmarks (#87, 7b: a region's `landmarks` off), a
    /// long leg with no close estimate (none from the hierarchy, or one
    /// divided by more than `profiles::POTENTIAL_LAMBDA_MAX`, as v2 counts close)
    /// may settle `PREPARING_SETTLED`, as a custom profile's does: Alleycat,
    /// Explore and Chill walks, and rider settings such as cargo or hills
    /// sought, which a map with landmarks searched under them and their
    /// weighting, or not at all. Drives keep their own budget. A map with
    /// landmarks, or with no hierarchy, keeps today's.
    pub(crate) fn loose_leg_budget(&self, control: &mut SearchControl, m: &Metric, a: &Snap, b: &Snap) {
        if self.hierarchy.is_some()
            && self.landmarks.is_empty()
            && self.tiles.is_empty()
            && !m.is_car()
            && m.potential.as_ref().is_none_or(|e| e.looseness() > profiles::POTENTIAL_LAMBDA_MAX)
            && graph::haversine(a.point, b.point) >= f64::from(m.p.long_leg_m)
        {
            control.max_settled = control.max_settled.max(profiles::PREPARING_SETTLED);
        }
    }

    pub(crate) fn search(&self, m: &Metric, a: &Snap, b: &Snap, control: &SearchControl) -> Result<Route, Problem> {
        let mut search = self.searches.lock().unwrap().pop().unwrap_or_else(|| Search::new(self.g));
        search.control = control.clone();
        self.loose_leg_budget(&mut search.control, m, a, b);
        let found = search.route(self.g, m, a, b);
        let gave_up = search.gave_up;
        self.return_search(search);
        if control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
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
    /// them (#135: `plan::capped_with`, every search past the same points),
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
        let mut search = self.searches.lock().unwrap().pop().unwrap_or_else(|| Search::new(self.g));
        search.control = control.clone();
        self.loose_leg_budget(&mut search.control, m, a, b);
        search.control.max_settled = search.control.max_settled.min(most);
        // Each retry, and Direct's reference, gets the estimate its own
        // model has on this map: the hierarchy's where it bounds it (a
        // retry's higher distance influence keeps the leg's own λ), or
        // landmarks.
        let metric_for = |p| {
            let potential = self.potential_for(&p);
            let r = Metric::lazy(self.g, p);
            let r = if r.p.custom {
                self.bounded_by_any(r)
            } else {
                r.with_landmarks(&self.landmarks).with_tiles(&self.tiles)
            };
            Arc::new(r.with_potential(potential).with_overlay_from(m))
        };
        let biggest = std::cell::Cell::new(0);
        // The model's own first search's work, whether it found a way, ran
        // out or was cancelled (`Ladder::first`).
        let first = std::cell::Cell::new(None);
        let found = plan::capped_with(&mut search, self.g, m, a, b, metric_for, |s, m| {
            let found = match passes {
                None => s.route(self.g, m, a, b),
                Some(passes) => s.route_passing(self.g, m, a, b, passes),
            };
            biggest.set(biggest.get().max(s.settled));
            if first.get().is_none() {
                first.set(Some(s.settled));
            }
            found
        });
        let gave_up = search.gave_up;
        let ladder = Ladder {
            reached: search.stages_reached,
            biggest: biggest.get(),
            first: first.get().unwrap_or(0),
        };
        self.return_search(search);
        let result = (|| {
            if control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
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
}
