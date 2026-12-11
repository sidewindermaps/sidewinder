//! `POST /v1/isochrone`: where a traveller can get from a point within a few
//! times, as polygons (docs/API.md).
//!
//! One outward search, the tree `/v1/matrix` uses, to the longest band: every
//! point along a usable street is timed as reach would time it (the
//! traveller's own route there, under the mode, profile and settings). The
//! search also stops at a cost cap (`CAP`, widened while much is left
//! unsettled and that's falling), and at a work budget (`WIDEN_UNTIL`):
//! finding every place's own route would take a whole city, where Calm
//! prices a long busy road far above its quiet streets. Places it leaves
//! unsettled get a lower bound on their time instead
//! (`Tree::timed_streets`), and so do places where Calm's distance cap would
//! give /v1/route a more direct route: the area can be larger than the routes
//! would make it there, never smaller. The points are drawn on a grid and
//! contoured per band (`sidewinder_core::isochrone`).

use super::*;
use crate::admission::{queue_started, run_within};
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::isochrone::{self, Shape};
use sidewinder_core::plan;
use sidewinder_core::search::{CapCheck, Earliest, Fastest, Sampled, Sampling, TimedHints, WORK_CHUNK};
use sidewinder_core::search::{SearchControl, Snap, Tree};
use std::ops::Range;
use std::sync::atomic::Ordering as AtomicOrdering;
use tokio::sync::Semaphore;

/// The most bands a call can ask for, and the longest.
pub const MAX_BANDS: usize = 3;
pub const MAX_BAND_S: f64 = 3600.0;

/// The search's first cost cap, as a multiple of the cost at which half of
/// what it has settled is past the longest band; then it widens the cap by
/// `WIDEN` while more than `UNSETTLED` of what could be in time is still
/// unsettled, and that share fell by a tenth or more (`FALLING`) at the last
/// widening. It stops wherever it stands at `WIDEN_UNTIL` directions settled.
pub const CAP: f32 = 1.5;
pub const UNSETTLED: f64 = 0.03;
pub const WIDEN: f32 = 1.5;
pub const FALLING: f64 = 0.9;
pub const WIDEN_UNTIL: usize = 1_000_000;

/// Direct's search for Safer's distance cap: to the longest band, its cost
/// capped as the isochrone's own is first (`CAP`), and at most this many
/// settled.
pub const DIRECT_UNTIL: usize = 500_000;

/// By bike: a 25 m grid, streets widened by up to 100 m at riding pace (18
/// km/h), outlines simplified to 20 m, holes under a hectare filled. On foot:
/// 10 m, 50 m at walking pace (5 km/h), 10 m, a quarter of a hectare. A band
/// of more than 2,000 points is drawn again on cells half as big again.
pub const BIKE: Shape = Shape {
    cell: 25.0,
    buffer: 100.0,
    speed: 5.0,
    tolerance: 20.0,
    max_vertices: 2000,
    min_hole: 10_000.0,
};
pub const FOOT: Shape = Shape {
    cell: 10.0,
    buffer: 50.0,
    speed: 5.0 / 3.6,
    tolerance: 10.0,
    max_vertices: 2000,
    min_hole: 2_500.0,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct IsochroneBody {
    pub from: Vec<f64>,
    #[serde(default)]
    /// Walking sides (#79): absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// Seconds: 1 to 3 of them, each more than 0 and at most an hour.
    #[serde(default = "default_bands")]
    pub bands: Vec<f64>,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { IsochroneBody => Isochrone }

fn default_bands() -> Vec<f64> {
    vec![600.0, 1200.0, 1800.0]
}

/// What an isochrone is drawn from (`timed`): each street's points in a run
/// (the start first, alone), with their seconds; points on streets nobody
/// reaches in time; and how the search went.
pub struct Timing {
    pub points: Vec<([f64; 2], f32)>,
    pub runs: Vec<Range<usize>>,
    pub beside: Vec<[f64; 2]>,
    /// Directions settled, every search's.
    pub settled: usize,
    /// The search's settled count and unsettled share at each stage.
    pub stages: Vec<(usize, f64)>,
    pub sampled: Sampled,
}

impl Timing {
    /// Whether the search did what it sets out to: settled all but `UNSETTLED`
    /// of what could be in time (all of it, when it ran to its own bound), or
    /// at least every place its lower bound would put in time. Not when it
    /// stopped at its work limit, or where settling more stopped helping, with
    /// more of the area left to the bound.
    pub fn complete(&self) -> bool {
        self.sampled.bounded == 0 || self.stages.last().is_some_and(|&(_, share)| share <= UNSETTLED)
    }
}

/// Whether `fwd`, `Fastest`, and `aux` can run concurrently on `control` with
/// guaranteed identical results to sequential execution (none can run out of
/// the shared work allowance either way).
fn isochrone_trees_fit(control: &SearchControl, g: &Graph) -> bool {
    let fastest_max = control.max_settled.min(g.n_edges() * 2);
    // Include generous headroom for widening's `Earliest` scans too so running
    // `aux` concurrently never starves `fwd` on tight synthetic budgets.
    let need = WIDEN_UNTIL
        .saturating_add(DIRECT_UNTIL)
        .saturating_add(fastest_max.saturating_mul(5))
        .saturating_add(4 * WORK_CHUNK);
    control.max_settled >= WIDEN_UNTIL && control.work.remaining() >= need
}

/// Run the forward search and widening loop, reusing `Earliest`'s pages across
/// iterations and returning the final `Earliest` table for `timed_streets`.
fn search_and_widen(g: &Graph, m: &Metric, src: &Snap, longest: f32, fwd: &mut Tree) -> Result<(Vec<(usize, f64)>, Earliest), SearchStopped> {
    fwd.forward_time_capped(g, m, src, longest, CAP, WIDEN_UNTIL);
    let mut stages = Vec::new();
    let mut last = f64::INFINITY;
    let mut earliest: Option<Earliest> = None;
    loop {
        fwd.result()?;
        let (share, bound) = fwd.unsettled_bound(g, m, src, longest, earliest.take())?;
        earliest = Some(bound);
        stages.push((fwd.settled, share));
        if !(share > UNSETTLED && share <= FALLING * last && fwd.settled < WIDEN_UNTIL && fwd.widen(g, m, WIDEN, WIDEN_UNTIL)) {
            break;
        }
        last = share;
    }
    fwd.result()?;
    Ok((stages, earliest.expect("at least one stage")))
}

/// The isochrone's search and its points, as /v1/isochrone makes them:
/// `fwd` searches `m` from `src` to `longest` seconds, and `aux` Direct's
/// model for Calm's distance cap (`direct`, when `m` has the cap).
#[allow(clippy::too_many_arguments)]
pub fn timed(
    g: &Graph,
    m: &Metric,
    direct: Option<&Metric>,
    src: &Snap,
    longest: f32,
    shape: &Shape,
    fwd: &mut Tree,
    aux: &mut Tree,
) -> Result<Timing, SearchStopped> {
    timed_with(None, g, m, direct, src, longest, shape, fwd, aux)
}

#[allow(clippy::too_many_arguments)]
fn timed_with(
    app: Option<&App>,
    g: &Graph,
    m: &Metric,
    direct: Option<&Metric>,
    src: &Snap,
    longest: f32,
    shape: &Shape,
    fwd: &mut Tree,
    aux: &mut Tree,
) -> Result<Timing, SearchStopped> {
    aux.control = fwd.control.clone();
    let (stages, earliest, fastest, direct_searched) = if let Some(app) = app
        && let Some(d_metric) = direct
        && m.p.detour_cap > 0.0
        && isochrone_trees_fit(&fwd.control, g)
        && let Some(worker) = app.admission.try_helper()
    {
        let helper_control = fwd.control.clone();
        let (main_res, helper_fastest) = std::thread::scope(|s| {
            let helper = s.spawn(|| {
                let _worker = worker;
                let fastest = Fastest::new(g, m, src, longest, &helper_control);
                if fastest.stopped.is_none() {
                    aux.forward_time_capped(g, d_metric, src, longest, CAP, DIRECT_UNTIL);
                }
                fastest
            });
            let main_res = search_and_widen(g, m, src, longest, fwd);
            let fastest = match helper.join() {
                Ok(f) => f,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            (main_res, fastest)
        });
        let (stages, earliest) = main_res?;
        let direct_searched = helper_fastest.stopped.is_none();
        (stages, earliest, Some(helper_fastest), direct_searched)
    } else {
        let (stages, earliest) = search_and_widen(g, m, src, longest, fwd)?;
        (stages, earliest, None, false)
    };
    let mut points = vec![(src.point, 0.0)];
    let mut runs: Vec<Range<usize>> = Vec::new();
    runs.push(0..1);
    let mut beside = Vec::new();
    let how = Sampling {
        seconds: longest,
        step: shape.cell / 2.0,
        top_speed: top_speed(&m.p),
        margin: shape.buffer,
    };
    let cap = direct.map(|direct| CapCheck {
        direct,
        tree: aux,
        factor: CAP,
        budget: DIRECT_UNTIL,
    });
    let hints = TimedHints {
        earliest: Some(earliest),
        fastest,
        direct_searched,
    };
    let sampled = {
        let helpers = app.map(|a| a.admission.try_helpers(3)).unwrap_or_default();
        let threads = 1 + helpers.len();
        fwd.timed_streets_into_parallel(g, m, src, how, cap, hints, threads, &mut points, &mut runs, &mut beside)?
    };
    fwd.control.request_result()?;
    Ok(Timing {
        points,
        runs,
        beside,
        settled: fwd.settled + sampled.settled,
        stages,
        sampled,
    })
}

impl App {
    pub fn isochrone(&self, body: &IsochroneBody) -> Result<Value, Problem> {
        self.isochrone_controlled(body, &SearchControl::request())
    }

    pub(super) fn isochrone_controlled(&self, body: &IsochroneBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        let from = point(&body.from)?;
        if !(1..=MAX_BANDS).contains(&body.bands.len()) || !body.bands.iter().all(|&b| b.is_finite() && b > 0.0 && b <= MAX_BAND_S) {
            return Err(Problem::bad("Bands are 1 to 3 times in seconds, each more than 0 and at most 3600."));
        }
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let map = self
            .maps
            .iter()
            .find(|m| m.owns(from) && m.holds(from))
            .or_else(|| self.maps.iter().find(|m| m.holds(from)))
            .ok_or_else(off_map)?;
        let g = map.g;
        let resolved = body.avoid.resolve(map, &p);
        let m = resolved.metric.clone();
        let src = map.snap(&m, from)?;
        let longest = body.bands.iter().cloned().fold(0.0, f64::max) as f32;
        let shape = if p.foot { FOOT } else { BIKE };
        // Calm's distance cap measures a route against Direct's, as /v1/route does.
        let direct = (m.p.detour_cap > 0.0)
            .then(|| plan::direct_params(&m))
            .flatten()
            .map(|d| (*map.metric(&d)).clone().with_overlay_from(&m));
        let (mut fwd, mut aux) = map
            .trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| (Tree::new(g), Tree::new(g)));
        fwd.control = control.clone();
        let timing = timed_with(Some(self), g, &m, direct.as_ref(), &src, longest, &shape, &mut fwd, &mut aux);
        map.return_trees(fwd, aux);
        let timing = timing.map_err(stopped)?;
        let bands: Vec<f32> = body.bands.iter().map(|&b| b as f32).collect();
        let areas = {
            let helpers = self.admission.try_helpers(3);
            let threads = 1 + helpers.len();
            isochrone::areas_until_parallel(&timing.points, &timing.runs, &timing.beside, &bands, &shape, threads, &|| {
                control.cancelled.load(AtomicOrdering::Relaxed)
            })
        };
        if control.cancelled.load(AtomicOrdering::Relaxed) {
            return Err(stopped(SearchStopped::Cancelled));
        }
        // Coordinates are on core's 1e-5 degree lattice, as checked there.
        let bands: Vec<Value> = body
            .bands
            .iter()
            .zip(areas)
            .map(|(&time, polygons)| {
                // Whole seconds as sent: 600, not 600.0.
                let time = if time.fract() == 0.0 { json!(time as i64) } else { json!(time) };
                json!({"duration": time, "area": {"type": "MultiPolygon", "coordinates": polygons}})
            })
            .collect();
        let mut out = json!({"attribution": *sidewinder_core::credit::MAP, "bands": bands, "complete": timing.complete(), "meta": self.meta(started, Some(timing.settled), &[map])});
        body.avoid.respond(&mut out, &[(&resolved, None)], false);
        Ok(out)
    }
}

/// Isochrones at once, at most: a third of the searches (at least one), so a
/// burst of them leaves room for routes.
pub(super) fn slots(workers: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new((workers / 3).max(1)))
}

/// Shared-pool keys may hold at most half the server's isochrone capacity (at least one).
pub fn shared_pool_slots(workers: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(((workers / 3).max(1) / 2).max(1)))
}

pub(super) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body: IsochroneBody = match crate::read_gated(&app, &grant, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    serve(app, body, queue_started(), QUEUE_WAIT).await
}

/// One deadline, `wait` from `started`, covers both the isochrone slot and
/// the search after it: a busy server answers 503 within `wait` of arrival.
async fn serve(app: Arc<App>, body: IsochroneBody, started: Instant, wait: Duration) -> Response {
    if started.elapsed() >= wait {
        return answer(Err(busy()));
    }
    let street = body.street().clone();
    let what = street::log_line("isochrone", &street, body.bands.len());
    let Ok(Ok(slot)) = tokio::time::timeout_at((started + wait).into(), app.admission.isochrone.clone().acquire_owned()).await else {
        eprintln!("{what}: busy after {} ms", (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0);
        return answer(Err(busy()));
    };
    run_within(app, what, started, wait, move |app, control| {
        let _slot = slot;
        app.isochrone_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use std::sync::OnceLock;

    fn app() -> Arc<App> {
        static G: OnceLock<&'static Graph> = OnceLock::new();
        let g = G.get_or_init(|| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
            let extract = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
            Box::leak(Box::new(sidewinder_build::build(extract, None).unwrap().0))
        });
        Arc::new(App::new(g).with_workers(3))
    }

    /// A request waits for a slot, then a search, within one deadline from its
    /// arrival: a slot freed part-way doesn't earn a fresh wait for a search.
    #[tokio::test]
    async fn the_slot_and_the_search_share_one_deadline() {
        let app = app();
        let n_slots = app.admission.isochrone.available_permits() as u32;
        let slots = app.admission.isochrone.clone().acquire_many_owned(n_slots).await.unwrap();
        let workers = app
            .admission
            .search
            .clone()
            .acquire_many_owned(app.admission.search.available_permits() as u32)
            .await
            .unwrap();
        let wait = Duration::from_millis(600);
        let body: IsochroneBody = street::read(json!({"from":[-90.1995,38.6],"bands":[60]})).unwrap();
        let started = Instant::now();
        let task = tokio::spawn(serve(app.clone(), body, started, wait));
        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(slots);
        let response = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let took = started.elapsed();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["code"], "busy");
        assert_eq!(body["reason"], "queue");
        assert!(took >= wait, "answered early: {took:?}");
        assert!(took < wait + Duration::from_millis(200), "waits added up: {took:?}");
        assert_eq!(app.admission.isochrone.available_permits() as u32, n_slots, "the slot was returned");
        drop(workers);
    }

    /// A third of the searches, so 4 of the server's 12, and always one.
    #[test]
    fn isochrones_take_a_third_of_the_searches() {
        assert_eq!(super::slots(12).available_permits(), 4);
        assert_eq!(super::slots(4).available_permits(), 1);
        assert_eq!(super::slots(1).available_permits(), 1);
        for workers in [1, 4, 6, 9, 12, 24] {
            let shared = super::slots(workers).available_permits();
            assert_eq!(super::shared_pool_slots(workers).available_permits(), (shared / 2).max(1));
        }
    }

    /// Running with idle helpers, with all workers saturated (0 helpers), and
    /// under concurrent contention all return bit-identical polygons and work
    /// counts, and release every search permit cleanly.
    #[test]
    fn parallel_helpers_and_saturated_workers_match_bit_for_bit() {
        let app = app();
        let bodies: Vec<IsochroneBody> = [
            json!({"from": [-90.2600, 38.6060], "mode": "bike", "profile": "safer", "bands": [120, 300, 600]}),
            json!({"from": [-90.2600, 38.6060], "mode": "bike", "profile": "direct", "bands": [120, 300, 600]}),
            json!({"from": [-90.2600, 38.6060], "mode": "walk", "profile": "chill", "bands": [120, 300, 600]}),
        ]
        .into_iter()
        .map(|j| street::read(j).unwrap())
        .collect();

        let strip_ms = |mut v: Value| {
            if let Some(meta) = v.get_mut("meta").and_then(Value::as_object_mut) {
                meta.remove("ms");
            }
            v
        };

        let mut expected = Vec::new();
        for body in &bodies {
            let parallel = strip_ms(app.isochrone(body).unwrap());
            assert_eq!(app.admission.search.available_permits(), 3);
            let _busy = app.admission.search.clone().try_acquire_many_owned(3).unwrap();
            let saturated = strip_ms(app.isochrone(body).unwrap());
            drop(_busy);
            assert_eq!(app.admission.search.available_permits(), 3);
            assert_eq!(parallel, saturated, "parallel helper output diverged from saturated single-worker output");
            expected.push(parallel);
        }

        // Concurrent requests saturating every worker must finish without deadlock and match.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..6)
                .map(|i| {
                    let app = app.clone();
                    let body = &bodies[i % bodies.len()];
                    let want = &expected[i % expected.len()];
                    s.spawn(move || {
                        let got = strip_ms(app.isochrone(body).unwrap());
                        assert_eq!(&got, want);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
        });
        assert_eq!(app.admission.search.available_permits(), 3);
    }
}
