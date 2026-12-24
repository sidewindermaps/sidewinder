use super::*;
use crate::admission::run;
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::loops::{self, Target};
use sidewinder_core::search::{Search, SearchControl};

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopBody {
    pub from: Vec<f64>,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    pub distance: Option<f64>,
    /// Target seconds at the route's own speeds.
    pub duration: Option<f64>,
    #[serde(default)]
    pub seed: i64,
    #[serde(default)]
    pub avoid: Avoid,
    /// Places worth seeing, passed on the loop (`pass_places::on_loops`).
    #[serde(default, rename = "passPlaces")]
    pub pass_places: Option<crate::PassPlaces>,
    /// What the turn steps say beside a direction (`cues`).
    #[serde(default)]
    pub cues: Vec<crate::Cue>,
    /// Include standardized measured route summary (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    /// Populate `summary.character.highlights[].places` from the mounted place source (default `false`).
    #[serde(default, rename = "characterPlaces")]
    pub character_places: bool,
    /// Optional local wall-clock departure time (`YYYY-MM-DDTHH:MM[:SS]`, no UTC `Z` or offset)
    /// for `.char` time-of-day activity modulation and `characterPlaces` opening-hours filtering.
    #[serde(default, deserialize_with = "crate::tradeoffs::optional_some")]
    pub at: Option<String>,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { LoopBody => Loop }

impl LoopBody {
    fn target(&self) -> Result<Target, Problem> {
        let mode = self.street().mode;
        let foot = mode == "walk";
        match (self.distance, self.duration) {
            (Some(m), None) if m.is_finite() && m > 0.0 => {
                let (min, max) = if foot { (500.0, 30_000.0) } else { (1000.0, 100_000.0) };
                if m > max {
                    return Err(Problem::new(400, "too_far", too_far(mode)));
                }
                if m < min {
                    return Err(Problem::bad(format!("A loop needs at least {min} metres.")));
                }
                Ok(Target::Distance(m))
            }
            (None, Some(s)) if s.is_finite() && s > 0.0 => {
                let min = if foot { 360.0 } else { 300.0 };
                if s > 21_600.0 {
                    return Err(Problem::new(400, "too_far", "A loop can take up to six hours."));
                }
                if s < min {
                    return Err(Problem::bad(format!("A loop needs at least {min} seconds.")));
                }
                Ok(Target::Time(s))
            }
            _ => Err(Problem::bad("Give a loop one positive distance in metres or duration in seconds.")),
        }
    }
}

impl App {
    pub fn loop_route(&self, body: &LoopBody) -> Result<Value, Problem> {
        self.loop_controlled(body, &SearchControl::request())
    }

    pub(super) fn loop_controlled(&self, body: &LoopBody, control: &SearchControl) -> Result<Value, Problem> {
        self.loop_controlled_inner(body, control, false)
    }

    fn loop_controlled_inner(&self, body: &LoopBody, control: &SearchControl, with_profile: bool) -> Result<Value, Problem> {
        let started = Instant::now();
        let from = point(&body.from)?;
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let tod_weights = street::parse_at_param(body.at.as_deref(), p.is_car())?;
        let target = body.target()?;
        let cues = crate::Cues::of(&body.cues);
        crate::cues::refuse(p.is_car(), cues)?;
        if body.character_places && !body.summary {
            return Err(Problem::bad("characterPlaces requires summary: true."));
        }
        // Places worth seeing: checked before anything is searched.
        let pass_places = body.pass_places.as_ref().map(|ask| ask.check_loop(p.foot)).transpose()?;
        let maps = self.plan(&[from, from])?;
        let map = maps[0];
        street::validate_character_on_maps(&body.street().custom_char, &[map])?;
        street::apply_tod_weights_for_maps(&mut p, tod_weights, &[map]);
        let resolved = body.avoid.resolve_controlled(map, &p, control)?;
        let m = resolved.metric.clone();
        let start = map.snap(&m, from)?;
        let mut search = map
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(map.g));
        search.control = control.clone();
        let result = if pass_places.is_some() {
            loops::plan_geometric(map.g, &m, &map.snapper, &mut search, &start, target, body.seed)
        } else {
            loops::plan(map.g, &m, &map.snapper, &mut search, &start, target, body.seed)
        };
        map.return_search(search);
        if control.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(stopped(SearchStopped::Cancelled));
        }
        let mut route = result
            .map_err(stopped)?
            .ok_or_else(|| Problem::new(422, "no_route", "Couldn't find a loop that length here. Try another length or start."))?;
        // Places worth seeing: the plain loop above, then a loop
        // past places, where one passes the checks.
        let mut settled = route.settled;
        let passed_places = match &pass_places {
            None => None,
            Some(ask) => {
                let trip = crate::pass_places::LoopTrip {
                    p: &p,
                    map,
                    m: &m,
                    from,
                    start: &start,
                    target,
                    seed: body.seed,
                    control,
                };
                let found = self.loop_past_places(ask, &trip, &route)?;
                settled += found.outcome.work;
                if let Some(past) = found.route {
                    route = past;
                }
                Some((ask, found.outcome))
            }
        };
        let leg = [crate::shape::Leg {
            g: map.g,
            m: &m,
            crossings: &map.crossings,
            route: &route,
        }];
        let opts = crate::shape::ShapeOptions {
            cues,
            summary: body.summary,
            character_places: body.character_places,
            ..crate::shape::ShapeOptions::default()
        };
        let mut full = crate::shape::shape_legs_full(&m.p, &leg, opts, false, &[], passed_places.is_some(), |answer, _, line| {
            if let Some((ask, outcome)) = &passed_places {
                answer.pass_places = Some(outcome.answer_on(line, ask.within()));
            }
        });
        // Landmarks at the turns' corners: one read of the places along the loop.
        if cues.landmark && control.is_cancelled() {
            return Err(stopped(SearchStopped::Cancelled));
        }
        let landmarks = cues.landmark.then(|| {
            let steps = full.answer.steps.as_deref_mut().unwrap_or(&mut []);
            self.landmarks_typed(&full.line, steps, &full.corners)
        });
        let mut attribution = crate::shape::Attribution::Static(crate::elevation_attribution_ref(&maps));
        let mut meta = self.meta_typed(started, Some(settled), &maps);
        if let Some((_, outcome)) = &passed_places {
            // The places index consulted, and the credits of the places named.
            meta.places = Some(outcome.snapshot.iter().cloned().collect());
            attribution.merge(&outcome.credits);
        }
        if let Some(landmarks) = landmarks {
            landmarks.apply(&mut meta, &mut attribution);
        }
        if body.character_places {
            let (open_at, open_filter) = match &passed_places {
                Some((ask, _)) if ask.open_at().is_some() => (ask.open_at(), ask.open_filter()),
                _ => (body.at.as_deref(), body.at.as_ref().map(|_| crate::place_source::OpenFilter::OpenOrUnknown)),
            };
            let mut char_places_budget = crate::route::CharacterPlacesBudget::new();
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
        full.answer.avoid = body.avoid.response(&[(&resolved, Some(&route))], true);
        if with_profile {
            full.answer.profile = Some(street::echo_for_params(self, body.street(), &p, std::slice::from_ref(&map.region)));
        }
        let mut out = serde_json::to_value(&full.answer).expect("loop answer");
        out["loop"] =
            json!({"target": match target { Target::Distance(m) => json!({"distance": m}), Target::Time(s) => json!({"duration": s}) }, "seed": body.seed});
        Ok(out)
    }
}

pub(super) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (LoopBody, _) = match crate::read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // Places passed is a request gate, as on a route.
    if body.pass_places.is_some() {
        uses.push(crate::gates::Capability::PASS_PLACES);
    }
    if app.place_source.is_some() && (body.character_places || Cues::of(&body.cues).landmark) && !uses.contains(&crate::gates::Capability::PLACES) {
        uses.push(crate::gates::Capability::PLACES);
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    let street = body.street().clone();
    if let Err(p) = street::parse_at_param(body.at.as_deref(), street.mode == "car") {
        return answer(Err(p));
    }
    let what = street::log_line("loop", &street, 1);
    run(app, what, move |app, control| app.loop_controlled_inner(&body, control, true)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use tower::ServiceExt;

    fn app() -> Arc<App> {
        static G: OnceLock<&'static Graph> = OnceLock::new();
        let g = G.get_or_init(|| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
            let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
            Box::leak(Box::new(sidewinder_build::build(ex, None).unwrap().0))
        });
        Arc::new(App::new(g))
    }
    fn body(value: Value) -> LoopBody {
        crate::street::read(value).unwrap()
    }
    fn request() -> Value {
        json!({"from":[-90.2555,38.6075],"distance":2000})
    }

    #[tokio::test]
    async fn endpoint_returns_one_closed_route_and_is_deterministic() {
        let app = app();
        for mode in ["bike", "walk"] {
            let mut value = request();
            value["mode"] = json!(mode);
            let req = Request::post("/v1/loop")
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap();
            let response = router(app.clone()).oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let mut a: Value = serde_json::from_slice(&bytes).unwrap();
            let mut b = app.loop_route(&body(value.clone())).unwrap();
            a["meta"]["ms"] = json!(0);
            b["meta"]["ms"] = json!(0);
            // The HTTP answer adds the profile it was routed on.
            assert!(a.as_object_mut().unwrap().remove("profile").is_some());
            assert_eq!(a, b);
            assert_eq!(a["loop"], json!({"target":{"distance":2000.0},"seed":0}));
            let coords = a["geometry"]["coordinates"].as_array().unwrap();
            assert_eq!(coords.first(), coords.last());
            assert!((1700.0..=2300.0).contains(&a["distance"].as_f64().unwrap()));
            for key in ["duration", "ascent", "descent", "steps", "classes", "infra", "crossings", "meta"] {
                assert!(!a[key].is_null(), "{key}");
            }
            assert!(
                a["steps"].as_array().unwrap().iter().all(|s| s["maneuver"] != "waypoint"),
                "artificial anchors aren't stops"
            );
            let p = app.builtin(mode, "explore");
            let map = &app.maps[0];
            let m = map.metric(&p);
            let start = map.snap(&m, [-90.2555, 38.6075]).unwrap();
            let r = loops::plan(map.g, &m, &map.snapper, &mut Search::new(map.g), &start, Target::Distance(2000.0), 0)
                .unwrap()
                .unwrap();
            assert!(loops::reuse(map.g, &r, &start) <= 0.15);
            let mut timed = value;
            timed.as_object_mut().unwrap().remove("distance");
            timed["duration"] = json!(r.time);
            let timed = app.loop_route(&body(timed)).unwrap();
            assert!((timed["duration"].as_f64().unwrap() / r.time - 1.0).abs() <= 0.151);
        }
    }

    #[test]
    fn validates_targets_mode_profile_rider_and_coverage() {
        let app = app();
        let cases = [
            (json!({"distance":null}), "bad_request"),
            (json!({"distance":-1}), "bad_request"),
            (json!({"distance":0}), "bad_request"),
            (json!({"distance":999}), "bad_request"),
            (json!({"distance":100001}), "too_far"),
            (json!({"mode":"walk","distance":30001}), "too_far"),
            (json!({"mode":"walk","distance":499}), "bad_request"),
            (json!({"duration":1000}), "bad_request"),
            (json!({"distance":null,"duration":0}), "bad_request"),
            (json!({"distance":null,"duration":21601}), "too_far"),
            (json!({"distance":null,"duration":299}), "bad_request"),
            (json!({"mode":"car"}), "bad_request"),
            (json!({"profile":"scofflaw"}), "bad_request"),
            (json!({"profile":"scenic"}), "bad_request"),
            (json!({"preferences": {"hills": 9}}), "bad_request"),
            (json!({"from":[181,0]}), "bad_request"),
            (json!({"from":[0]}), "bad_request"),
            (json!({"from":[0,0]}), "off_map"),
            (json!({"from":[-90.29,38.69]}), "not_near"),
            (json!({"distance":100000}), "no_route"),
        ];
        for (changes, code) in cases {
            let mut value = request();
            value.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
            assert_eq!(crate::street::read::<LoopBody>(value).and_then(|b| app.loop_route(&b)).unwrap_err().code, code);
        }
        for (mode, distance) in [("bike", 1000), ("bike", 100000), ("walk", 500), ("walk", 30000)] {
            let b = body(json!({"from":[0,0],"mode":mode,"distance":distance}));
            assert!(b.target().is_ok());
        }
        assert_eq!(
            app.loop_route(&body(json!({"from":[-90.29,38.69],"distance":2000}))).unwrap_err().code,
            "not_near"
        );
        assert_eq!(
            app.loop_route(&body(json!({"from":[-90.2555,38.6075],"distance":100000}))).unwrap_err().code,
            "no_route"
        );
        let mut b = body(request());
        b.distance = Some(f64::NAN);
        assert!(b.target().is_err());
        b.distance = Some(f64::INFINITY);
        assert!(b.target().is_err());
        assert!(serde_json::from_value::<LoopBody>(json!({"from":[0,0],"distance":2000,"seed":0.5})).is_err());
    }

    #[tokio::test]
    async fn auth_json_method_and_body_limits_match_route() {
        let base = app();
        let app = Arc::new(App::new(base.maps[0].g).with_keys(vec!["test".into()]));
        for (method, auth, payload, status, code) in [
            ("POST", false, request().to_string(), 401, "unauthorized"),
            ("GET", true, String::new(), 405, "method_not_allowed"),
            ("POST", true, "{".into(), 400, "bad_request"),
            ("POST", true, " ".repeat((1 << 20) + 1), 413, "too_large"),
        ] {
            let mut req = Request::builder().method(method).uri("/v1/loop").header("content-type", "application/json");
            if auth {
                req = req.header("authorization", "Bearer test");
            }
            let r = router(app.clone()).oneshot(req.body(Body::from(payload)).unwrap()).await.unwrap();
            assert_eq!(r.status().as_u16(), status);
            let bytes = to_bytes(r.into_body(), 4096).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["code"], code);
        }
    }

    #[test]
    fn controlled_endpoint_does_not_hide_cancellation_or_work_limit() {
        let app = app();
        let body = body(request());
        let control = SearchControl {
            max_settled: 0,
            ..SearchControl::default()
        };
        assert_eq!(app.loop_controlled(&body, &control).unwrap_err().code, "search_exhausted");
        control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(app.loop_controlled(&body, &control).unwrap_err().code, "cancelled");
    }
}
