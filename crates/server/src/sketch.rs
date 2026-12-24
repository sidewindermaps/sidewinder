use super::*;
use crate::admission::run;
use axum::extract::State;
use serde::Deserialize;
use sidewinder_core::graph;
use sidewinder_core::search::{Search, SearchControl};
use sidewinder_core::sketch;

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SketchBody {
    /// The drawn line's points.
    pub line: Vec<Vec<f64>>,
    #[serde(default)]
    /// Walking sides: absent keeps the model's default (on for walks).
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// What the turn steps say beside a direction (`cues`).
    #[serde(default)]
    pub cues: Vec<crate::Cue>,
    /// Include standardized measured route summary (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { SketchBody => Sketch }

impl App {
    pub fn sketch(&self, body: &SketchBody) -> Result<Value, Problem> {
        self.sketch_controlled(body, &SearchControl::request())
    }

    pub(super) fn sketch_controlled(&self, body: &SketchBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        if !(2..=2000).contains(&body.line.len()) {
            return Err(Problem::bad("A sketch needs 2 to 2000 points."));
        }
        let points = body.line.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
        let mut p = body.street().params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let cues = crate::Cues::of(&body.cues);
        crate::cues::refuse(p.is_car(), cues)?;
        let length: f64 = points.windows(2).map(|w| graph::haversine(w[0], w[1])).sum();
        if length > 150_000.0 {
            return Err(Problem::new(400, "too_far", "A sketch can be up to 150 km long."));
        }
        if length < 1.0 {
            return Err(Problem::bad("Draw a line at least a metre long."));
        }
        // Like a loop, a sketch is continuous on one regional map. Never
        // pretend intermediate samples are stops at which maps can change.
        let holds = |m: &&Map| points.iter().all(|&p| m.holds(p));
        let map = self
            .maps
            .iter()
            .filter(holds)
            .find(|m| m.owns(points[0]))
            .or_else(|| self.maps.iter().find(holds))
            .ok_or_else(off_map)?;
        let resolved = body.avoid.resolve_controlled(map, &p, control)?;
        let m = resolved.metric.clone();
        let start = map.snap(&m, points[0])?;
        let end = if sketch::is_closed(&points) {
            start
        } else {
            map.snap(&m, *points.last().unwrap())?
        };
        let mut search = map
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(map.g));
        search.control = control.clone();
        let result = sketch::fit(map.g, &m, &map.snapper, &mut search, &points, &start, &end);
        map.return_search(search);
        control.request_result().map_err(stopped)?;
        let fit = result
            .map_err(stopped)?
            .ok_or_else(|| Problem::new(422, "no_route", "Couldn't fit that drawing to streets. Try drawing closer to a street or path."))?;
        let (mut out, corners) = crate::shape::shape_cued_with_summary(map.g, &m, std::slice::from_ref(&fit.route), &map.crossings, cues, body.summary);
        // Landmarks at the turns' corners: one read of the places along the line.
        let landmarks = if cues.landmark {
            if control.is_cancelled() {
                return Err(stopped(sidewinder_core::search::SearchStopped::Cancelled));
            }
            Some(self.landmarks(&mut out, &corners))
        } else {
            None
        };
        out["attribution"] = crate::elevation_attribution(&[map]);
        out["meta"] = self.meta(started, Some(fit.route.settled), &[map]);
        if let Some(landmarks) = landmarks {
            landmarks.answer(&mut out);
        }
        body.avoid.respond(&mut out, &[(&resolved, Some(&fit.route))], true);
        out["sketch"] = json!({"meanOffset": (fit.offsets.mean * 10.0).round() / 10.0, "maxOffset": (fit.offsets.max * 10.0).round() / 10.0});
        Ok(out)
    }
}

pub(super) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (SketchBody, Vec<crate::gates::Capability>) = match crate::read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    if app.place_source.is_some() && crate::Cues::of(&body.cues).landmark && !uses.contains(&crate::gates::Capability::PLACES) {
        uses.push(crate::gates::Capability::PLACES);
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    let street = body.street().clone();
    let what = street::log_line("sketch", &street, body.line.len());
    run(app, what, move |app, control| {
        app.sketch_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
    })
    .await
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
    fn request() -> Value {
        json!({"line":[[-90.259,38.6076],[-90.258,38.6077],[-90.256,38.6073],[-90.254,38.6077],[-90.25,38.6076]]})
    }
    fn body(value: Value) -> SketchBody {
        crate::street::read(value).unwrap()
    }

    #[tokio::test]
    async fn fixture_is_one_route_deterministic_without_stops_or_reuse() {
        let app = app();
        for mode in ["bike", "walk"] {
            for profile in [if mode == "bike" { "safer" } else { "chill" }, "direct", "explore"] {
                let mut value = request();
                value["mode"] = json!(mode);
                value["profile"] = json!(profile);
                let req = Request::post("/v1/sketch")
                    .header("content-type", "application/json")
                    .body(Body::from(value.to_string()))
                    .unwrap();
                let response = router(app.clone()).oneshot(req).await.unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
                assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
                let mut a: Value = serde_json::from_slice(&bytes).unwrap();
                let mut b = app.sketch(&body(value.clone())).unwrap();
                a["meta"]["ms"] = json!(0);
                b["meta"]["ms"] = json!(0);
                assert!(a.as_object_mut().unwrap().remove("profile").is_some());
                assert_eq!(a, b);
                for key in [
                    "distance",
                    "duration",
                    "ascent",
                    "descent",
                    "geometry",
                    "steps",
                    "classes",
                    "infra",
                    "crossings",
                    "meta",
                    "sketch",
                ] {
                    assert!(!a[key].is_null(), "{key}");
                }
                assert!(a["steps"].as_array().unwrap().iter().all(|s| s["maneuver"] != "waypoint"));
                assert!(a["sketch"]["maxOffset"].as_f64().unwrap() < 150.0);
                let map = &app.maps[0];
                let m = map.metric(&app.builtin(mode, profile));
                let points: Vec<[f64; 2]> = serde_json::from_value(value["line"].clone()).unwrap();
                let start = map.snap(&m, points[0]).unwrap();
                let end = map.snap(&m, *points.last().unwrap()).unwrap();
                let fit = sketch::fit(map.g, &m, &map.snapper, &mut Search::new(map.g), &points, &start, &end)
                    .unwrap()
                    .unwrap();
                assert_eq!(sketch::reuse(map.g, &fit.route, &start, &end), 0.0);
            }
        }
    }

    #[test]
    fn validates_points_lengths_models_rider_and_map() {
        let app = app();
        for (changes, code) in [
            (json!({"line":[]}), "bad_request"),
            (json!({"line":[[0,0]]}), "bad_request"),
            (json!({"line":vec![[0,0];2001]}), "bad_request"),
            (json!({"line":[[0,0],[0,0]]}), "bad_request"),
            (json!({"line":[[0],[1,0]]}), "bad_request"),
            (json!({"line":[[181,0],[0,0]]}), "bad_request"),
            (json!({"line":[[0,91],[0,0]]}), "bad_request"),
            (json!({"line":[[0,0],[0,1],[0,0]]}), "too_far"),
            (json!({"line":[[0,0],[0.01,0]]}), "off_map"),
            (json!({"line":[[-90.29,38.69],[-90.2555,38.6075]]}), "not_near"),
            (json!({"line":[[-90.259,38.6076],[-90.29,38.69],[-90.25,38.6076]]}), "no_route"),
            (json!({"mode":"car"}), "bad_request"),
            (json!({"profile":"scofflaw"}), "bad_request"),
            (json!({"profile":"other"}), "bad_request"),
            (json!({"preferences": {"hills": 9}}), "bad_request"),
        ] {
            let mut value = request();
            value.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
            assert_eq!(crate::street::read::<SketchBody>(value).and_then(|b| app.sketch(&b)).unwrap_err().code, code);
        }
        let mut invalid = body(request());
        invalid.line[0][0] = f64::NAN;
        assert_eq!(app.sketch(&invalid).unwrap_err().code, "bad_request");
        invalid.line[0][0] = f64::INFINITY;
        assert_eq!(app.sketch(&invalid).unwrap_err().code, "bad_request");
        // 2000 uneven/repeated points are accepted, rather than route's 30.
        let mut many = body(request());
        many.line.splice(1..1, std::iter::repeat_n(many.line[0].clone(), 1995));
        assert!(app.sketch(&many).is_ok());
    }

    #[test]
    fn closed_and_nearly_closed_strokes_return_to_the_same_snap() {
        let app = app();
        for gap in [0.0, 15.0, 60.0] {
            let value = json!({"line":[
                [-90.259,38.6076], [-90.254,38.6076], [-90.254,38.609],
                [-90.259,38.609], [-90.259,38.6076 + gap / 111195.0]
            ]});
            let out = app.sketch(&body(value)).unwrap();
            let coords = out["geometry"]["coordinates"].as_array().unwrap();
            assert_eq!(coords.first() == coords.last(), gap <= 50.0);
            assert!(out["distance"].as_f64().unwrap() > 500.0);
            assert!(out["steps"].as_array().unwrap().iter().all(|s| s["maneuver"] != "waypoint"));
        }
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
            let mut req = Request::builder().method(method).uri("/v1/sketch").header("content-type", "application/json");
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
    fn controlled_endpoint_reports_cancellation_and_work_limit() {
        let app = app();
        let body = body(request());
        let control = SearchControl {
            max_settled: 0,
            ..SearchControl::default()
        };
        assert_eq!(app.sketch_controlled(&body, &control).unwrap_err().code, "search_exhausted");
        control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(app.sketch_controlled(&body, &control).unwrap_err().code, "cancelled");

        // Landmark cue check also refuses when cancelled without invoking PlaceSource.
        let mut landmark_req = request();
        landmark_req["cues"] = json!(["landmark"]);
        assert_eq!(
            app.sketch_controlled(&super::tests::body(landmark_req), &control).unwrap_err().code,
            "cancelled"
        );
    }
}
