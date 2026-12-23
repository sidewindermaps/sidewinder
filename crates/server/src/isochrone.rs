//! `POST /v1/isochrone`: where a traveller can get from a point within a few
//! times, as polygons (docs/API.md).
//!
//! One outward search, the tree `/v1/matrix` uses, to the longest band: every
//! point along a usable street is timed as reach would time it (the
//! traveller's own route there, under the mode, profile and settings). The
//! search also stops at a cost cap (`CAP`, widened while much is left
//! unsettled and that's falling), and at a work budget (`WIDEN_UNTIL`):
//! finding every place's own route would take a whole city, where Safer
//! prices a long busy road far above its quiet streets. Places it leaves
//! unsettled get a lower bound on their time instead
//! (`Tree::timed_streets`), and so do places where Safer's distance cap would
//! give /v1/route a more direct route: the area can be larger than the routes
//! would make it there, never smaller. The points are drawn on a grid and
//! contoured per band (`sidewinder_core::isochrone`).

use super::*;
use crate::admission::{queue_started, run_within_limits};
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::isochrone::{self, Shape};
use sidewinder_core::plan;
use sidewinder_core::search::{CapCheck, Earliest, Fastest, Sampled, Sampling, TimedHints, WorkBudget};
use sidewinder_core::search::{SearchControl, Snap, Tree};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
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
/// By car: a 120 m grid, streets widened by up to 300 m at urban driving pace
/// (54 km/h), outlines simplified to 60 m, holes under 5 hectares filled.
pub const CAR: Shape = Shape {
    cell: 120.0,
    buffer: 300.0,
    speed: 15.0,
    tolerance: 60.0,
    max_vertices: 2000,
    min_hole: 50_000.0,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IsochroneDirection {
    #[default]
    From,
    To,
}

fn deserialize_direction<'de, D: serde::Deserializer<'de>>(d: D) -> Result<IsochroneDirection, D::Error> {
    let s = String::deserialize(d)?;
    match s.as_str() {
        "from" => Ok(IsochroneDirection::From),
        "to" => Ok(IsochroneDirection::To),
        _ => Err(serde::de::Error::custom("direction is \"from\" or \"to\".")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
pub struct IsochroneBody {
    pub from: Vec<f64>,
    #[serde(default, deserialize_with = "deserialize_direction")]
    /// Travel direction: `"from"` (default, outward from `from`) or `"to"` (inward toward `from`).
    pub direction: IsochroneDirection,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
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

/// Aborts a speculative helper scope if the main search fails or unwinds,
/// without touching the caller's `SearchControl::cancelled` flag.
struct AbortGuard<'a> {
    flag: &'a AtomicBool,
    armed: bool,
}

impl Drop for AbortGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, AtomicOrdering::Relaxed);
        }
    }
}

/// Run the forward or backward search and widening loop, reusing `Earliest`'s
/// pages across iterations and returning the final `Earliest` table for `timed_streets`.
fn search_and_widen(g: &Graph, m: &Metric, src: &Snap, longest: f32, backward: bool, fwd: &mut Tree) -> Result<(Vec<(usize, f64)>, Earliest), SearchStopped> {
    if backward {
        fwd.backward_time_capped(g, m, src, longest, CAP, WIDEN_UNTIL);
    } else {
        fwd.forward_time_capped(g, m, src, longest, CAP, WIDEN_UNTIL);
    }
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

/// Inputs for `timed`: the graph, metric, optional `direct` metric for
/// Safer's distance cap, snapped anchor point, longest band in seconds, and grid shape.
pub struct TimedInput<'a, 'b> {
    pub g: &'a Graph,
    pub m: &'a Metric<'b>,
    pub direct: Option<&'a Metric<'b>>,
    pub src: &'a Snap,
    pub longest: f32,
    pub shape: &'a Shape,
}

/// The isochrone's search and its points, as /v1/isochrone makes them:
/// `fwd` searches `m` from `src` to `longest` seconds, and `aux` Direct's
/// model for Safer's distance cap (`direct`, when `m` has the cap).
pub fn timed(input: &TimedInput<'_, '_>, fwd: &mut Tree, aux: &mut Tree) -> Result<Timing, SearchStopped> {
    timed_with(None, input, false, fwd, aux)
}

/// Reverse isochrone mirror of [`timed`]: places from which a traveller can
/// reach `input.src` within `input.longest` seconds.
pub fn timed_backward(input: &TimedInput<'_, '_>, fwd: &mut Tree, aux: &mut Tree) -> Result<Timing, SearchStopped> {
    timed_with(None, input, true, fwd, aux)
}

fn timed_with(app: Option<&App>, input: &TimedInput<'_, '_>, backward: bool, fwd: &mut Tree, aux: &mut Tree) -> Result<Timing, SearchStopped> {
    let TimedInput {
        g,
        m,
        direct,
        src,
        longest,
        shape,
    } = *input;
    aux.control = fwd.control.clone();
    let (stages, earliest, fastest, direct_searched) = if let Some(app) = app
        && let Some(d_metric) = direct
        && m.p.detour_cap > 0.0
        && !fwd.control.is_cancelled()
        && fwd.control.max_settled > 0
        && fwd.control.work.remaining() > 0
        && let Some(worker) = app.admission.try_helper()
    {
        // Run `Fastest` and speculative `aux` on isolated work budgets sharing
        // cancellation and a per-scope abort flag, then charge `fwd.control`
        // deterministically after join so unused `aux` work and `WorkBatch`
        // chunks can never starve `fwd`/`Earliest` on tight budgets.
        let scope_abort = Arc::new(AtomicBool::new(false));
        let initial_remaining = fwd.control.work.remaining();
        let fastest_control = SearchControl {
            work: Arc::new(WorkBudget::new(initial_remaining)),
            ..fwd.control.with_abort(scope_abort.clone())
        };
        let aux_base = fwd.control.with_abort(scope_abort.clone());
        let car_ends = m.is_car().then(|| {
            if backward {
                sidewinder_core::car::Ends::to(m, src.edge)
            } else {
                sidewinder_core::car::Ends::from(m, src.edge)
            }
        });
        let (main_res, helper_fastest, helper_ran_aux) = std::thread::scope(|s| {
            let helper = s.spawn(|| {
                let _worker = worker;
                let fastest = if backward {
                    Fastest::new_backward_with_ends(g, m, src, longest, car_ends.as_ref(), &fastest_control)
                } else {
                    Fastest::new_with_ends(g, m, src, longest, car_ends.as_ref(), &fastest_control)
                };
                let mut ran_aux = false;
                if fastest.stopped.is_none() && !aux_base.is_cancelled() {
                    let aux_limit = DIRECT_UNTIL.min(initial_remaining.saturating_sub(fastest.settled));
                    if aux_limit > 0 {
                        aux.control = SearchControl {
                            work: Arc::new(WorkBudget::new(aux_limit)),
                            ..aux_base
                        };
                        if backward {
                            aux.backward_time_capped(g, d_metric, src, longest, CAP, DIRECT_UNTIL);
                        } else {
                            aux.forward_time_capped(g, d_metric, src, longest, CAP, DIRECT_UNTIL);
                        }
                        ran_aux = true;
                    }
                }
                (fastest, ran_aux)
            });
            let mut abort_guard = AbortGuard {
                flag: &scope_abort,
                armed: true,
            };
            let main_res = search_and_widen(g, m, src, longest, backward, fwd);
            if main_res.is_ok() {
                abort_guard.armed = false;
            }
            drop(abort_guard);
            let (fastest, ran_aux) = match helper.join() {
                Ok(r) => r,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            (main_res, fastest, ran_aux)
        });
        aux.control = fwd.control.clone();
        let (stages, earliest) = main_res?;
        if helper_fastest.stopped == Some(SearchStopped::Cancelled) || fwd.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        fwd.control.work.charge(helper_fastest.settled)?;
        if let Some(reason) = helper_fastest.stopped {
            return Err(reason);
        }
        (stages, earliest, Some(helper_fastest), helper_ran_aux)
    } else {
        let (stages, earliest) = search_and_widen(g, m, src, longest, backward, fwd)?;
        (stages, earliest, None, false)
    };
    fwd.control.request_result()?;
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
        let helpers = if hints.can_parallel(m, how, cap.is_some()) {
            app.map(|a| a.admission.try_helpers(3)).unwrap_or_default()
        } else {
            Vec::new()
        };
        let threads = 1 + helpers.len();
        fwd.timed_streets_into_parallel(g, m, src, how, cap, hints, threads, &mut points, &mut runs, &mut beside)
    };
    let sampled = match sampled {
        Ok(s) => {
            if direct_searched && s.work[1] > 0 {
                fwd.control.work.charge(s.work[1])?;
            }
            s
        }
        Err(e) => {
            if direct_searched && e == SearchStopped::Exhausted && aux.result() == Err(SearchStopped::Exhausted) {
                let _ = fwd.control.work.charge(aux.settled);
            }
            return Err(e);
        }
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
        let backward = body.direction == IsochroneDirection::To;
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
        if p.is_car() && map.g.car_ways.is_empty() {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        let drive = p
            .is_car()
            .then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        let control = drive.as_ref().unwrap_or(control);
        let g = map.g;
        let resolved = body.avoid.resolve_controlled(map, &p, control)?;
        let m = resolved.metric.clone();
        let src = map.snap(&m, from)?;
        let longest = body.bands.iter().cloned().fold(0.0, f64::max) as f32;
        let m = if m.p.car_turn_per_km > 0.0 {
            Arc::new(m.for_drive_leg(f64::from(longest) * 15.0))
        } else {
            m
        };
        let shape = if p.is_car() {
            CAR
        } else if p.foot {
            FOOT
        } else {
            BIKE
        };
        // Safer's distance cap measures a route against Direct's, as /v1/route does.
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
        if p.is_car() {
            fwd.set_car_ends(if backward {
                sidewinder_core::car::Ends::to(&m, src.edge)
            } else {
                sidewinder_core::car::Ends::from(&m, src.edge)
            });
        }
        let input = TimedInput {
            g,
            m: &m,
            direct: direct.as_ref(),
            src: &src,
            longest,
            shape: &shape,
        };
        let timing = timed_with(Some(self), &input, backward, &mut fwd, &mut aux);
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
    let (body, mut uses): (IsochroneBody, Vec<gates::Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    if street.mode == "car" {
        match gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if let Err(r) = gates::check(&app, &grant, &uses) {
        return *r;
    }
    serve(app, body, queue_started(), QUEUE_WAIT).await
}

/// One deadline, `wait` from `started`, covers any car slot, the isochrone
/// slot, and the search after them: a busy server answers 503 within `wait` of
/// arrival. Taking the car slot before the isochrone slot ensures queued car
/// isochrones never hold bike/walk isochrone slots while waiting on `car`.
async fn serve(app: Arc<App>, body: IsochroneBody, started: Instant, wait: Duration) -> Response {
    if started.elapsed() >= wait {
        return answer(Err(busy()));
    }
    let street = body.street().clone();
    let car = street.mode == "car";
    let what = street::log_line("isochrone", &street, body.bands.len());
    let deadline: tokio::time::Instant = (started + wait).into();
    let car_permit = if car {
        let Ok(Ok(permit)) = tokio::time::timeout_at(deadline, app.admission.car.clone().acquire_owned()).await else {
            eprintln!("{what}: busy after {} ms", (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0);
            return answer(Err(busy()));
        };
        Some(permit)
    } else {
        None
    };
    let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, app.admission.isochrone.clone().acquire_owned()).await else {
        eprintln!("{what}: busy after {} ms", (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0);
        return answer(Err(busy()));
    };
    run_within_limits(app, what, started, wait, false, move |app, control| {
        let _car_permit = car_permit;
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

    /// Parallel speculative `aux` runs on its own work budget so tight `work.limit`
    /// budgets match sequential execution identically both when `direct_used == false`
    /// (speculative `aux` must not trigger `Exhausted`) and when `direct_used == true`.
    #[test]
    fn tight_budget_parallel_matches_sequential_with_and_without_direct_cap() {
        let app = app();
        let map = &app.maps[0];
        let g = map.g;
        let m = map.metric(&Params::builtin("safer", None).unwrap());
        let direct = map.metric(&plan::direct_params(&m).unwrap());
        let src = map.snap(&m, [-90.2600, 38.6060]).unwrap();

        // Short band (30 s): every safer route stays within the straight-line detour
        // limit so `direct_used == false` (`sampled.work[1] == 0`), even though
        // speculative `aux` settles dozens of directions.
        // Long band (600 s): detour cap consults `aux` (`direct_used == true`).
        let mut saw_unused = false;
        let mut saw_used = false;
        for longest in [30.0f32, 600.0] {
            let mut probe_aux = Tree::new(g);
            probe_aux.forward_time_capped(g, &direct, &src, longest, CAP, DIRECT_UNTIL);
            assert!(probe_aux.settled > 0, "expected speculative aux to settle > 0 at {longest}s");

            // Measure exact sequential work with an unbounded budget.
            let seq_ctrl = SearchControl::request();
            let (mut fwd_s, mut aux_s) = (Tree::new(g), Tree::new(g));
            fwd_s.control = seq_ctrl.clone();
            let input = TimedInput {
                g,
                m: &m,
                direct: Some(&direct),
                src: &src,
                longest,
                shape: &BIKE,
            };
            let seq = timed(&input, &mut fwd_s, &mut aux_s).unwrap();
            let w_seq = seq_ctrl.work.used();
            assert!(w_seq > 0);
            if seq.sampled.work[1] == 0 {
                saw_unused = true;
            } else {
                saw_used = true;
            }

            // Tight budget: just enough for sequential (`w_seq + 1`), far below `w_seq + probe_aux.settled`
            // when `direct_used == false`. Both sequential and parallel must succeed identically.
            let tight_ok = w_seq + 1;
            if seq.sampled.work[1] == 0 {
                assert!(
                    w_seq + probe_aux.settled > tight_ok,
                    "test requires speculative aux ({}) to exceed remaining tight budget (1)",
                    probe_aux.settled
                );
            }
            let par_ctrl = SearchControl {
                work: Arc::new(WorkBudget::new(tight_ok)),
                ..SearchControl::default()
            };
            let (mut fwd_p, mut aux_p) = (Tree::new(g), Tree::new(g));
            fwd_p.control = par_ctrl.clone();
            let par = timed_with(Some(&app), &input, false, &mut fwd_p, &mut aux_p).unwrap();
            assert_eq!(par_ctrl.work.used(), w_seq, "parallel work.used diverged at {longest}s");
            assert_eq!(par.settled, seq.settled);
            assert_eq!(par.sampled.work, seq.sampled.work);
            assert_eq!(par.runs, seq.runs);
            assert_eq!(par.points.len(), seq.points.len());
            for (a, b) in par.points.iter().zip(&seq.points) {
                assert_eq!(a.0[0].to_bits(), b.0[0].to_bits());
                assert_eq!(a.0[1].to_bits(), b.0[1].to_bits());
                assert_eq!(a.1.to_bits(), b.1.to_bits());
            }
            assert_eq!(par.beside, seq.beside);
            assert_eq!(app.admission.search.available_permits(), 3);

            // One unit below sequential's required work: both sequential and parallel must fail
            // identically with `Exhausted` and exact `work.used() == w_seq - 1`.
            let tight_fail = w_seq - 1;
            let seq_fail_ctrl = SearchControl {
                work: Arc::new(WorkBudget::new(tight_fail)),
                ..SearchControl::default()
            };
            let (mut fwd_sf, mut aux_sf) = (Tree::new(g), Tree::new(g));
            fwd_sf.control = seq_fail_ctrl.clone();
            assert_eq!(timed(&input, &mut fwd_sf, &mut aux_sf).err(), Some(SearchStopped::Exhausted));
            let par_fail_ctrl = SearchControl {
                work: Arc::new(WorkBudget::new(tight_fail)),
                ..SearchControl::default()
            };
            let (mut fwd_pf, mut aux_pf) = (Tree::new(g), Tree::new(g));
            fwd_pf.control = par_fail_ctrl.clone();
            assert_eq!(
                timed_with(Some(&app), &input, false, &mut fwd_pf, &mut aux_pf).err(),
                Some(SearchStopped::Exhausted)
            );
            assert_eq!(par_fail_ctrl.work.used(), seq_fail_ctrl.work.used());
            assert_eq!(app.admission.search.available_permits(), 3);
        }
        assert!(saw_unused, "expected a band with direct_used == false");
        assert!(saw_used, "expected a band with direct_used == true");
    }

    /// `timed_with` never acquires sampling helpers when `!can_parallel` (e.g. a long
    /// non-safer trip without precomputed `Fastest`), and aborts its speculative helper
    /// promptly on `search_and_widen` failure without mutating caller `control.cancelled`.
    #[test]
    fn timed_with_skips_helpers_when_not_can_parallel_and_aborts_on_main_err() {
        let app = app();
        let map = &app.maps[0];
        let g = map.g;
        let direct = map.metric(&Params::builtin("direct", None).unwrap());
        let safer = map.metric(&Params::builtin("safer", None).unwrap());
        let src = map.snap(&direct, [-90.2600, 38.6060]).unwrap();

        // #4: `direct` (detour_cap == 0) + 3600s band triggers `long == true` with
        // `fastest == None`, so `can_parallel == false`: permits must stay at 3 throughout.
        assert!(top_speed(&direct.p) * 3600.0 >= f64::from(direct.p.long_leg_m));
        let done = AtomicBool::new(false);
        let min_permits = std::sync::atomic::AtomicUsize::new(3);
        let (mut fwd, mut aux) = (Tree::new(g), Tree::new(g));
        fwd.control = SearchControl::request();
        let res = std::thread::scope(|s| {
            let watcher = s.spawn(|| {
                while !done.load(AtomicOrdering::Relaxed) {
                    min_permits.fetch_min(app.admission.search.available_permits(), AtomicOrdering::Relaxed);
                    std::thread::yield_now();
                }
            });
            let input = TimedInput {
                g,
                m: &direct,
                direct: None,
                src: &src,
                longest: 3600.0,
                shape: &BIKE,
            };
            let res = timed_with(Some(&app), &input, false, &mut fwd, &mut aux);
            done.store(true, AtomicOrdering::Relaxed);
            watcher.join().unwrap();
            res
        });
        assert!(res.is_ok());
        assert_eq!(min_permits.load(AtomicOrdering::Relaxed), 3, "acquired helpers during single-threaded fallback");
        assert_eq!(app.admission.search.available_permits(), 3);

        // #5: When `search_and_widen` fails with `Exhausted`, helper aborts via its
        // per-scope flag without mutating caller's `control.cancelled`, and work/permits match.
        for control in [
            SearchControl {
                max_settled: 15,
                ..SearchControl::request()
            },
            SearchControl {
                work: Arc::new(WorkBudget::new(15)),
                ..SearchControl::request()
            },
        ] {
            let (mut fwd, mut aux) = (Tree::new(g), Tree::new(g));
            fwd.control = control.clone();
            let input = TimedInput {
                g,
                m: &safer,
                direct: Some(&direct),
                src: &src,
                longest: 600.0,
                shape: &BIKE,
            };
            let err = timed_with(Some(&app), &input, false, &mut fwd, &mut aux).err();
            assert_eq!(err, Some(SearchStopped::Exhausted));
            assert!(!control.cancelled.load(AtomicOrdering::Relaxed), "caller cancelled flag was mutated");
            assert_eq!(control.work.used(), 15);
            assert_eq!(app.admission.search.available_permits(), 3);
        }
    }
}
