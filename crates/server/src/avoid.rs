//! Request-only heads-ups. A client owns visibility, moderation and expiry.
use super::*;
use serde::Deserialize;
use serde::{Deserializer, de::Error};
use sidewinder_core::cost::Overlay;
use sidewinder_core::route::Route;

/// Omitted is distinct from an explicitly supplied empty list. Null is invalid.
#[derive(Default)]
pub struct Avoid(Option<Vec<Entry>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Entry {
    id: String,
    #[serde(default, deserialize_with = "optional_point")]
    point: Option<[f64; 2]>,
    #[serde(default, deserialize_with = "optional_polygon")]
    polygon: Option<Vec<[f64; 2]>>,
    #[serde(default, deserialize_with = "optional_f64")]
    radius: Option<f64>,
    /// Seconds on an ideal street, like a turn's price. Ignored when `hard: true`.
    #[serde(default, rename = "penalty", deserialize_with = "optional_f64")]
    penalty_seconds: Option<f64>,
    #[serde(default)]
    hard: bool,
    #[serde(default, deserialize_with = "optional_mode")]
    mode: Option<Mode>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Bike,
    Walk,
    Car,
}
fn optional_point<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[f64; 2]>, D::Error> {
    <[f64; 2]>::deserialize(d).map(Some)
}
fn optional_polygon<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<[f64; 2]>>, D::Error> {
    Vec::<[f64; 2]>::deserialize(d).map(Some)
}
fn optional_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}
fn optional_mode<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Mode>, D::Error> {
    Mode::deserialize(d).map(Some)
}
const DEFAULT_RADIUS_M: f64 = 15.0;
const DEFAULT_PENALTY_S: f64 = 120.0;

impl<'de> Deserialize<'de> for Avoid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let entries = Vec::<Entry>::deserialize(d)?;
        validate(&entries).map_err(D::Error::custom)?;
        Ok(Self(Some(entries)))
    }
}

fn validate(entries: &[Entry]) -> Result<(), &'static str> {
    if entries.len() > 64 {
        return Err("avoid accepts at most 64 heads-ups.");
    }
    let mut total_area = 0.0f64;
    for e in entries {
        if !(1..=64).contains(&e.id.chars().count()) {
            return Err("each heads-up needs an id of 1 to 64 characters.");
        }
        match (&e.point, &e.polygon) {
            (Some(pt), None) => {
                if !(-180.0..=180.0).contains(&pt[0]) || !(-90.0..=90.0).contains(&pt[1]) {
                    return Err("a heads-up point must be [longitude, latitude] on Earth.");
                }
                let radius = e.radius.unwrap_or(DEFAULT_RADIUS_M);
                if !(1.0..=50.0).contains(&radius) {
                    return Err("a heads-up radius must be 1 to 50 metres.");
                }
            }
            (None, Some(ring)) => {
                if e.radius.is_some() {
                    return Err("radius is for point heads-ups, not polygons.");
                }
                total_area += sidewinder_core::snap::validate_polygon(ring)?;
                if total_area > sidewinder_core::snap::MAX_AVOID_TOTAL_AREA_M2 {
                    return Err("total avoid polygon area must be at most 100 square kilometres per request.");
                }
            }
            (Some(_), Some(_)) => return Err("a heads-up takes either a point or a polygon, not both."),
            (None, None) => return Err("each heads-up needs either a point or a polygon."),
        }
        let penalty = e.penalty_seconds.unwrap_or(DEFAULT_PENALTY_S);
        if !(0.0..=3600.0).contains(&penalty) {
            return Err("a heads-up penalty must be 0 to 3600 seconds.");
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Resolved {
    pub metric: Arc<Metric<'static>>,
    // Entry order is request order, including ignored and zero-cost entries.
    edges: Vec<Vec<u32>>,
    overlay: Option<Arc<Overlay>>,
}

impl Resolved {
    /// Reuses already-matched edges and their `Arc<Overlay>` on another compatible
    /// parameter set without re-running point/polygon spatial queries.
    pub(super) fn reapply(&self, map: &Map, p: &Params) -> Resolved {
        let base = map.metric(p);
        let metric = match &self.overlay {
            Some(ov) => Arc::new(base.with_overlay(ov.clone())),
            None => base,
        };
        Resolved {
            metric,
            edges: self.edges.clone(),
            overlay: self.overlay.clone(),
        }
    }
}

#[derive(serde::Serialize)]
pub(crate) struct AvoidAnswer<'a> {
    pub matched: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<Vec<&'a str>>,
}

impl Avoid {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(Vec::is_empty)
    }

    #[cfg(test)]
    pub(super) fn resolve(&self, map: &Map, p: &Params) -> Resolved {
        self.resolve_with_control(map, p, false, &sidewinder_core::search::SearchControl::default())
            .expect("unbounded avoid resolve")
    }

    pub(super) fn resolve_controlled(&self, map: &Map, p: &Params, control: &sidewinder_core::search::SearchControl) -> Result<Resolved, Problem> {
        self.resolve_with_control(map, p, false, control)
    }

    /// As `resolve_controlled`, for `/v1/route`, `/v1/matrix`, `/v1/transit`, and
    /// `/v1/journey`: where the map opens private streets at a trip's ends, a
    /// heads-up on one inside a gate matches it too.
    pub(super) fn resolve_for_route_controlled(&self, map: &Map, p: &Params, control: &sidewinder_core::search::SearchControl) -> Result<Resolved, Problem> {
        self.resolve_with_control(map, p, true, control)
    }

    fn resolve_with_control(
        &self,
        map: &Map,
        p: &Params,
        private_streets: bool,
        control: &sidewinder_core::search::SearchControl,
    ) -> Result<Resolved, Problem> {
        let base = map.metric(p);
        let Some(entries) = &self.0 else {
            return Ok(Resolved {
                metric: base,
                edges: Vec::new(),
                overlay: None,
            });
        };
        let opened = private_streets.then(|| map.opened(&base)).flatten();
        let m = opened.as_ref().unwrap_or(&base);
        let mut remaining = sidewinder_core::snap::MAX_AVOID_MATCHED_EDGES;
        let mut remaining_inspected = sidewinder_core::snap::MAX_AVOID_INSPECTED_EDGES;
        let mut edges: Vec<Vec<u32>> = Vec::with_capacity(entries.len());
        for e in entries {
            if let Err(reason) = control.request_result() {
                return Err(stopped(reason));
            }
            let applies = e.mode.as_ref().is_none_or(|mode| match mode {
                Mode::Car => p.is_car(),
                Mode::Walk => p.foot,
                Mode::Bike => !p.foot && !p.is_car(),
            });
            if !applies {
                edges.push(Vec::new());
                continue;
            }
            let matched = match (&e.point, &e.polygon) {
                (Some(pt), None) => map.snapper.within_radius(map.g, m, *pt, e.radius.unwrap_or(DEFAULT_RADIUS_M)),
                (None, Some(ring)) => map
                    .snapper
                    .within_polygon_budgeted(map.g, m, ring, Some(control), remaining, &mut remaining_inspected)
                    .map_err(|err| match err {
                        sidewinder_core::snap::AvoidPolygonStop::Stopped(reason) => stopped(reason),
                        sidewinder_core::snap::AvoidPolygonStop::MatchedCap => {
                            Problem::bad("avoid regions cover too many streets (at most 50,000 matched); use smaller areas.")
                        }
                        sidewinder_core::snap::AvoidPolygonStop::InspectedCap => {
                            Problem::bad("avoid regions scan too many streets (at most 500,000 inspected); use smaller or simpler areas.")
                        }
                    })?,
                _ => Vec::new(),
            };
            if matched.len() > remaining {
                return Err(Problem::bad(
                    "avoid regions cover too many streets (at most 50,000 matched); use smaller areas.",
                ));
            }
            remaining -= matched.len();
            edges.push(matched);
        }
        let penalties: Vec<_> = entries
            .iter()
            .zip(&edges)
            .filter(|(e, _)| !e.hard && e.penalty_seconds.unwrap_or(DEFAULT_PENALTY_S) > 0.0)
            .flat_map(|(e, edges)| {
                let p = e.penalty_seconds.unwrap_or(DEFAULT_PENALTY_S) as f32;
                edges.iter().map(move |&edge| (edge, p))
            })
            .collect();
        let blocked: Vec<_> = entries
            .iter()
            .zip(&edges)
            .filter(|(e, _)| e.hard)
            .flat_map(|(_, edges)| edges.iter().copied())
            .collect();
        let (metric, overlay) = if penalties.is_empty() && blocked.is_empty() {
            (base, None)
        } else {
            let ov = Arc::new(Overlay::with_blocked(penalties, blocked));
            (Arc::new(base.with_overlay(ov.clone())), Some(ov))
        };
        Ok(Resolved { metric, edges, overlay })
    }

    pub(crate) fn response<'a>(&'a self, maps: &[(&Resolved, Option<&Route>)], include_used: bool) -> Option<AvoidAnswer<'a>> {
        let entries = self.0.as_ref()?;
        let mut matched = Vec::new();
        let mut used = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            if maps.iter().any(|(r, _)| !r.edges[i].is_empty()) {
                matched.push(entry.id.as_str());
            }
            if include_used
                && maps
                    .iter()
                    .any(|(r, route)| route.is_some_and(|route| route.pieces.iter().any(|p| p.len > 0.0 && r.edges[i].binary_search(&(p.de >> 1)).is_ok())))
            {
                used.push(entry.id.as_str());
            }
        }
        Some(AvoidAnswer {
            matched,
            used: include_used.then_some(used),
        })
    }

    pub(super) fn respond(&self, out: &mut Value, maps: &[(&Resolved, Option<&Route>)], include_used: bool) {
        if let Some(answer) = self.response(maps, include_used) {
            out["avoid"] = serde_json::to_value(answer).expect("avoid answer");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use tower::ServiceExt;

    fn fixture() -> Arc<App> {
        static G: OnceLock<&'static Graph> = OnceLock::new();
        let g = G.get_or_init(|| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
            let ex = sidewinder_build::osm::Extract::read(&path, &std::env::temp_dir()).unwrap();
            Box::leak(Box::new(sidewinder_build::build(ex, None).unwrap().0))
        });
        Arc::new(App::new(g))
    }

    fn requests() -> Vec<(&'static str, Value)> {
        let (a, b) = ([-90.259, 38.6076], [-90.25, 38.6076]);
        vec![
            ("route", json!({"waypoints":[a,b]})),
            ("loop", json!({"from":a,"distance":2000})),
            ("sketch", json!({"line":[a,b]})),
            ("detours", json!({"from":a,"to":b,"stops":[b]})),
            ("matrix", json!({"from":a,"to":[b]})),
        ]
    }

    async fn post(app: &Arc<App>, endpoint: &str, body: &Value) -> (u16, Value) {
        let r = router(app.clone())
            .oneshot(
                Request::post(format!("/v1/{endpoint}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status().as_u16();
        let mut out: Value = serde_json::from_slice(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        if out.get("meta").is_some() {
            out["meta"]["ms"] = json!(0);
        }
        (status, out)
    }

    #[tokio::test]
    async fn every_endpoint_rejects_invalid_avoid_with_the_existing_error_shape() {
        let app = fixture();
        let valid = json!({"id":"hazard","point":[-90.255,38.6076]});
        let mut invalid = vec![
            Value::Null,
            json!({}),
            json!("hazard"),
            json!([null]),
            json!([true]),
            json!(vec![valid.clone(); 65]),
        ];
        for change in [
            json!({"id":""}),
            json!({"id":"x".repeat(65)}),
            json!({"id":1}),
            json!({"point":[0]}),
            json!({"point":[0,0,0]}),
            json!({"point":[181,0]}),
            json!({"point":[0,-91]}),
            json!({"point":null}),
            json!({"radius":0.9}),
            json!({"radius":50.1}),
            json!({"radius":"15"}),
            json!({"radius":null}),
            json!({"penalty":-0.1}),
            json!({"penalty":3600.1}),
            json!({"penalty":true}),
            json!({"mode":"plane"}),
            json!({"mode":null}),
            json!({"note":"not a routing instruction"}),
        ] {
            let mut e = valid.clone();
            e.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            invalid.push(json!([e]));
        }
        invalid.push(json!([{"point":[0,0]}]));
        for (endpoint, base) in requests() {
            for avoid in &invalid {
                let mut body = base.clone();
                body["avoid"] = avoid.clone();
                let (status, out) = post(&app, endpoint, &body).await;
                assert_eq!(status, 400, "{endpoint}: {body}");
                assert_eq!(out["code"], "bad_request");
                assert!(out["message"].as_str().unwrap().starts_with("Couldn't read that request: "));
                assert_eq!(out.as_object().unwrap().len(), 2);
            }
            // JSON has no non-finite numbers, including overflow on input.
            for literal in ["NaN", "Infinity", "-Infinity", "1e400"] {
                let mut body = base.clone();
                body["avoid"] = json!([valid.clone()]);
                let payload = body
                    .to_string()
                    .replace("\"id\":\"hazard\"", &format!("\"id\":\"hazard\",\"radius\":{literal}"));
                let r = router(app.clone())
                    .oneshot(
                        Request::post(format!("/v1/{endpoint}"))
                            .header("content-type", "application/json")
                            .body(Body::from(payload))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(r.status(), StatusCode::BAD_REQUEST);
            }
        }
    }

    #[test]
    fn validation_rejects_nonfinite_in_every_numeric_field_and_accepts_boundaries() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for field in 0..4 {
                let mut e: Entry = serde_json::from_value(json!({"id":"a","point":[0,0]})).unwrap();
                match field {
                    0 => e.point.as_mut().unwrap()[0] = value,
                    1 => e.point.as_mut().unwrap()[1] = value,
                    2 => e.radius = Some(value),
                    _ => e.penalty_seconds = Some(value),
                }
                assert!(validate(&[e]).is_err());
            }
        }
        for radius in [1, 50] {
            for penalty in [0, 3600] {
                let _: Avoid = serde_json::from_value(json!([{"id":"é".repeat(64),"point":[-180,90],"radius":radius,"penalty":penalty}])).unwrap();
            }
        }
        let _: Avoid = serde_json::from_value(json!(vec![json!({"id":"a","point":[0,0]}); 64])).unwrap();
    }

    #[test]
    fn no_avoid_empty_and_irrelevant_entries_keep_the_base_metric_itself() {
        let app = fixture();
        let map = &app.maps[0];
        for (mode, profile) in [("bike", "safer"), ("walk", "chill")] {
            let p = app.builtin(mode, profile);
            let base = map.metric(&p);
            for value in [
                None,
                Some(json!([])),
                Some(json!([{"id":"elsewhere","point":[0,0]}])),
                Some(json!([{"id":"zero","point":[-90.255,38.6076],"penalty":0}])),
            ] {
                let avoid = value.map_or_else(Avoid::default, |v| serde_json::from_value(v).unwrap());
                assert!(Arc::ptr_eq(&base, &avoid.resolve(map, &p).metric));
            }
        }
    }

    #[test]
    fn a_matched_stretch_only_touched_at_an_endpoint_is_not_used() {
        let app = fixture();
        let p = [-90.255, 38.6076];
        let out = app
            .route(
                &crate::street::read(json!({"waypoints":[p,p],
            "avoid":[{"id":"here","point":p,"radius":15}]}))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(out["distance"].as_f64(), Some(0.0));
        assert_eq!(out["avoid"], json!({"matched":["here"],"used":[]}));
    }

    #[tokio::test]
    async fn omitted_empty_zero_and_other_profile_preserve_every_answer_byte_except_diagnostics() {
        let app = fixture();
        for (endpoint, base) in requests() {
            let (status, original) = post(&app, endpoint, &base).await;
            assert_eq!(status, 200, "{original}");
            assert!(original.get("avoid").is_none());
            for avoid in [
                json!([]),
                json!([{"id":"zero","point":[-90.255,38.6076],"penalty":0}]),
                json!([{"id":"walk-only","point":[-90.255,38.6076],"mode":"walk"}]),
            ] {
                let mut body = base.clone();
                body["avoid"] = avoid;
                let (status, mut out) = post(&app, endpoint, &body).await;
                assert_eq!(status, 200, "{out}");
                let metadata = out.as_object_mut().unwrap().remove("avoid").unwrap();
                if body["avoid"][0]["mode"] == "walk" {
                    assert_eq!(metadata["matched"], json!([]));
                }
                assert_eq!(serde_json::to_vec(&out).unwrap(), serde_json::to_vec(&original).unwrap(), "{endpoint}");
            }
        }
    }

    #[tokio::test]
    async fn loops_and_sketches_change_choice_and_report_only_the_returned_path() {
        let app = fixture();
        for (endpoint, base) in requests().into_iter().filter(|(e, _)| matches!(*e, "loop" | "sketch")) {
            let (_, original) = post(&app, endpoint, &base).await;
            let coords = original["geometry"]["coordinates"].as_array().unwrap();
            let mut moved = false;
            for p in coords.iter().skip(2).take(coords.len().saturating_sub(4)).step_by(3) {
                let mut body = base.clone();
                body["avoid"] = json!([{"id":"on-route","point":[p[0],p[1]],"radius":5,"penalty":3600}]);
                let (status, out) = post(&app, endpoint, &body).await;
                if status == 200 && out["avoid"]["matched"] == json!(["on-route"]) && out["avoid"]["used"] == json!([]) {
                    assert_ne!(out["geometry"]["coordinates"], original["geometry"]["coordinates"]);
                    moved = true;
                    break;
                }
            }
            assert!(moved, "{endpoint} must find a fresh path around at least one interior heads-up");
        }
    }

    #[tokio::test]
    async fn polygon_and_hard_validation_rejects_bad_inputs_and_preserves_unknown_field_errors() {
        let app = fixture();
        let poly = json!([[-90.256, 38.607], [-90.254, 38.607], [-90.254, 38.608], [-90.256, 38.608]]);
        let bad_entries = vec![
            json!([{"id": "both", "point": [-90.255, 38.6076], "polygon": poly}]),
            json!([{"id": "neither"}]),
            json!([{"id": "poly-rad", "polygon": poly, "radius": 10}]),
            json!([{"id": "poly-null", "polygon": null}]),
            json!([{"id": "poly-2", "polygon": [[-90.256, 38.607], [-90.254, 38.607]]}]),
            json!([{"id": "poly-collinear", "polygon": [[-90.256, 38.607], [-90.255, 38.607], [-90.254, 38.607]]}]),
            json!([{"id": "hard-null", "polygon": poly, "hard": null}]),
            json!([{"id": "extra", "polygon": poly, "reason": "flood"}]),
            json!([{"id": "big-span", "polygon": [[-90.25, 38.6], [-90.249, 38.6], [-90.249, 38.9], [-90.25, 38.9]]}]),
            json!([{"id": "big-area", "polygon": [[-90.25, 38.6], [-90.10, 38.6], [-90.10, 38.75], [-90.25, 38.75]]}]),
        ];
        for (endpoint, base) in requests() {
            for avoid in &bad_entries {
                let mut body = base.clone();
                body["avoid"] = avoid.clone();
                let (status, out) = post(&app, endpoint, &body).await;
                assert_eq!(status, 400, "{endpoint}: {body} -> {out}");
                assert_eq!(out["code"], "bad_request");
            }
        }
    }

    #[tokio::test]
    async fn hard_polygon_blocks_bridge_with_tt_cch_across_modes_and_endpoints() {
        use sidewinder_core::hierarchy::{Junctions, OrderParams, TurnTable, junction_hierarchy, junction_order, turn_table};
        use sidewinder_core::test_support::Network;

        // East/west halves linked solely by a central bridge (edge 2: x from 0.001 to 0.002).
        let mut nodes = vec![[0, 0], [10000, 0], [20000, 0], [30000, 0]];
        for k in 0..210 {
            nodes.push([-(k + 1) * 500, 0]);
        }
        for k in 0..210 {
            nodes.push([30000 + (k + 1) * 500, 0]);
        }
        let mut n = Network::new(&nodes);
        n.edge(0, 1); // 0
        n.edge(2, 3); // 1
        n.edge(1, 2); // 2 (bridge)
        for k in 0..209 {
            n.edge(4 + k, 5 + k);
        }
        n.edge(0, 4);
        for k in 0..209 {
            n.edge(214 + k, 215 + k);
        }
        n.edge(3, 214);
        let mut built = n.build();
        let car_ways: Vec<sidewinder_core::car::CarWay> = (0..built.n_ways())
            .map(|_| sidewinder_core::car::CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            })
            .collect();
        built.car_ways = Box::leak(car_ways.into_boxed_slice());
        let g: &'static Graph = Box::leak(Box::new(built));
        let dir = std::env::temp_dir().join(format!("sw-hard-avoid-tt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let j = Junctions::of(g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();
        let hier_path = dir.join("b.swmap.hier");
        h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
        for name in ["direct", "walk-direct", "car"] {
            let p = Params::builtin(name, None).unwrap();
            let tp = turn_table::Profile::of(g, name, &p).unwrap();
            let tc = turn_table::customize(g, &h, &down, &tp);
            turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();
        }
        let pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier_path, g).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let mut map = Map::new(g);
        map.hierarchy = Some(pool);
        let app = Arc::new(App::of(map));
        let _ = TurnTable::bytes;

        let (a, b) = ([0.0005, 0.0], [0.0025, 0.0]);
        let bridge_poly = json!([[0.0012, -0.0005], [0.0018, -0.0005], [0.0018, 0.0005], [0.0012, 0.0005]]);

        for mode in ["bike", "walk", "car"] {
            // Soft polygon still crosses the bridge (since no detour exists).
            let (st, soft) = post(
                &app,
                "route",
                &json!({"waypoints": [a, b], "mode": mode, "profile": if mode == "car" { "fastest" } else { "direct" },
                    "avoid": [{"id": "br", "polygon": bridge_poly, "penalty": 600}]}),
            )
            .await;
            assert_eq!(st, 200, "{mode}: {soft}");
            assert_eq!(soft["avoid"], json!({"matched": ["br"], "used": ["br"]}));

            // Hard polygon strictly cuts the bridge -> 422 no_route on /v1/route (TT-CCH bypassed!).
            let (st, cut) = post(
                &app,
                "route",
                &json!({"waypoints": [a, b], "mode": mode, "profile": if mode == "car" { "fastest" } else { "direct" },
                    "avoid": [{"id": "br", "polygon": bridge_poly, "hard": true}]}),
            )
            .await;
            assert_eq!((st, cut["code"].as_str()), (422, Some("no_route")), "{mode}: {cut}");

            // Matrix reports null for the cut target.
            let (st, mat) = post(
                &app,
                "matrix",
                &json!({"from": a, "to": [b], "mode": mode, "profile": if mode == "car" { "fastest" } else { "direct" },
                    "avoid": [{"id": "br", "polygon": bridge_poly, "hard": true}]}),
            )
            .await;
            assert_eq!(st, 200, "{mode}: {mat}");
            assert!(mat["results"][0].is_null(), "{mode}: {mat}");
            assert_eq!(mat["avoid"]["matched"], json!(["br"]));

            // Detours fails base trip with 422 no_route.
            let (st, det) = post(
                &app,
                "detours",
                &json!({"from": a, "to": b, "stops": [a], "mode": mode, "profile": if mode == "car" { "fastest" } else { "direct" },
                    "avoid": [{"id": "br", "polygon": bridge_poly, "hard": true}]}),
            )
            .await;
            assert_eq!((st, det["code"].as_str()), (422, Some("no_route")), "{mode}: {det}");
        }

        // Endpoint inside a hard circle blocking the only nearby edge on scofflaw refuses snapping.
        let (st, blocked_snap) = post(
            &app,
            "route",
            &json!({"waypoints": [[0.0015, 0.0], b], "mode": "bike", "profile": "scofflaw",
                "avoid": [{"id": "all", "polygon": [[-0.02, -0.01], [0.02, -0.01], [0.02, 0.01], [-0.02, 0.01]], "hard": true}]}),
        )
        .await;
        assert_eq!((st, blocked_snap["code"].as_str()), (422, Some("not_near")));
    }

    #[tokio::test]
    async fn off_islands_never_teleports_across_short_hard_barrier() {
        use sidewinder_core::test_support::Network;
        // Small west side (< 5,000 edges) linked to a large east side by a 100 m bridge
        // (edge 2: x = 0.0010..0.0020), plus an east-side street running 100 m north of `a`
        // (within 500 m SNAP_M). If `off_islands` checked the overlaid metric, it would mistake
        // the west side for a disconnected island and teleport `a` north onto the east side.
        let mut nodes = vec![
            [0, 0],        // 0
            [10000, 0],    // 1 (west bridgehead)
            [20000, 0],    // 2 (east bridgehead, ~110 m away < 500 m)
            [80000, 0],    // 3 (far east destination > 500 m)
            [0, 1000],     // 4 (east-connected street ~110 m north of `a`)
            [20000, 1000], // 5
        ];
        for k in 0..210 {
            nodes.push([-(k + 1) * 500, 0]);
        }
        for k in 0..210 {
            nodes.push([80000 + (k + 1) * 500, 0]);
        }
        let mut n = Network::new(&nodes);
        n.edge(0, 1); // 0 (west)
        n.edge(2, 3); // 1 (east)
        n.edge(1, 2); // 2 (100 m bridge)
        n.edge(4, 5); // 3 (east-connected street 110 m north of `a`)
        n.edge(5, 2); // 4 (connects node 4/5 strictly to east side)
        for k in 0..209 {
            n.edge(6 + k, 7 + k);
        }
        n.edge(0, 6);
        for k in 0..209 {
            n.edge(216 + k, 217 + k);
        }
        n.edge(3, 216);
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let app = Arc::new(App::of(Map::new(g)));

        let (a, b) = ([0.0005, 0.0], [0.0075, 0.0]);
        let bridge_poly = json!([[0.0012, -0.0004], [0.0018, -0.0004], [0.0018, 0.0004], [0.0012, 0.0004]]);
        // Unblocked: routes across edge 2 cleanly.
        let (st, ok) = post(&app, "route", &json!({"waypoints": [a, b]})).await;
        assert_eq!(st, 200, "{ok}");
        // Hard-blocked: must return 422 no_route rather than teleporting `a` 110 m north onto edge 3.
        let (st, cut) = post(
            &app,
            "route",
            &json!({"waypoints": [a, b], "avoid": [{"id": "br", "polygon": bridge_poly, "hard": true}]}),
        )
        .await;
        assert_eq!((st, cut["code"].as_str()), (422, Some("no_route")), "{cut}");
    }

    #[tokio::test]
    async fn hard_barrier_does_not_teleport_via_off_islands_and_covers_all_avoid_endpoints() {
        use sidewinder_core::test_support::Network;
        // East/west halves linked by a single bridge (edge 2) across a 600 m gap (> 500 m SNAP_M),
        // with a small west island (< 5000 edges) and a separate edge inside 500 m of `b` only via barrier.
        let mut nodes = vec![
            [0, 0],     // 0
            [10000, 0], // 1 (west end of bridge)
            [70000, 0], // 2 (east end of bridge: 6 km away > 500 m)
            [80000, 0], // 3
        ];
        // Add parallel west edge 100 m north so `off_islands` would happily teleport onto it if mistaken!
        nodes.push([0, 1000]); // 4
        nodes.push([10000, 1000]); // 5
        for k in 0..210 {
            nodes.push([-(k + 1) * 500, 0]);
        }
        for k in 0..210 {
            nodes.push([80000 + (k + 1) * 500, 0]);
        }
        let mut n = Network::new(&nodes);
        n.edge(0, 1); // 0
        n.edge(2, 3); // 1
        n.edge(1, 2); // 2 (bridge)
        n.edge(4, 5); // 3 (disconnected stub within 500 m of west end)
        n.edge(0, 4); // 4
        for k in 0..209 {
            n.edge(6 + k, 7 + k);
        }
        n.edge(0, 6);
        for k in 0..209 {
            n.edge(216 + k, 217 + k);
        }
        n.edge(3, 216);
        let g: &'static Graph = Box::leak(Box::new(n.build()));
        let app = Arc::new(App::of(Map::new(g)));

        let (a, b) = ([0.0005, 0.0], [0.0075, 0.0]);
        let bridge_poly = json!([[0.003, -0.001], [0.005, -0.001], [0.005, 0.001], [0.003, 0.001]]);
        // Hard polygon cuts the bridge; destination is far away, so must return 422 no_route (never teleport).
        let (st, cut) = post(
            &app,
            "route",
            &json!({"waypoints": [a, b], "avoid": [{"id": "br", "polygon": bridge_poly, "hard": true}]}),
        )
        .await;
        assert_eq!((st, cut["code"].as_str()), (422, Some("no_route")), "{cut}");

        // Aggregate polygon area cap across two 60 km^2 polygons (120 km^2 > 100 km^2) -> 400 bad_request.
        let p1 = json!([[0.0, 0.0], [0.09, 0.0], [0.09, 0.06], [0.0, 0.06]]); // ~66 km^2
        let p2 = json!([[0.2, 0.0], [0.29, 0.0], [0.29, 0.06], [0.2, 0.06]]); // ~66 km^2
        let (st, over_area) = post(
            &app,
            "route",
            &json!({"waypoints": [a, b], "avoid": [
                {"id": "p1", "polygon": p1, "hard": true},
                {"id": "p2", "polygon": p2, "hard": true}
            ]}),
        )
        .await;
        assert_eq!((st, over_area["code"].as_str()), (400, Some("bad_request")), "{over_area}");

        // Overlapping soft + hard entries in both orders on /v1/route.
        for avoid in [
            json!([
                {"id": "soft", "polygon": bridge_poly, "penalty": 60},
                {"id": "hard", "polygon": bridge_poly, "hard": true}
            ]),
            json!([
                {"id": "hard", "polygon": bridge_poly, "hard": true},
                {"id": "soft", "polygon": bridge_poly, "penalty": 60}
            ]),
        ] {
            let (st, res) = post(&app, "route", &json!({"waypoints": [a, b], "avoid": avoid})).await;
            assert_eq!((st, res["code"].as_str()), (422, Some("no_route")), "{res}");
        }

        // /v1/isochrone, /v1/loop, /v1/sketch honor hard avoid polygons.
        let tg = fixture();
        let (ta, tb) = ([-90.259, 38.6076], [-90.25, 38.6076]);
        let mid_poly = json!([[-90.2555, 38.6065], [-90.2535, 38.6065], [-90.2535, 38.609], [-90.2555, 38.609]]);
        let (st, iso) = post(
            &tg,
            "isochrone",
            &json!({"from": ta, "bands": [300], "avoid": [{"id": "zone", "polygon": mid_poly, "hard": true}]}),
        )
        .await;
        assert_eq!(st, 200, "{iso}");
        assert_eq!(iso["avoid"]["matched"], json!(["zone"]));

        // Hard polygon forcing >2x detour on /v1/route (Safer's detour cap keeps hard exclusion!).
        let (st, detour_route) = post(
            &tg,
            "route",
            &json!({"waypoints": [ta, tb], "profile": "safer", "avoid": [{"id": "zone", "polygon": mid_poly, "hard": true}]}),
        )
        .await;
        assert_eq!(st, 200, "{detour_route}");
        assert_eq!(detour_route["avoid"]["used"], json!([]));

        for (ep, body) in [
            (
                "loop",
                json!({"from": ta, "distance": 2000, "avoid": [{"id": "zone", "polygon": mid_poly, "hard": true}]}),
            ),
            (
                "sketch",
                json!({"line": [ta, tb], "avoid": [{"id": "zone", "polygon": mid_poly, "hard": true}]}),
            ),
        ] {
            let (st, res) = post(&tg, ep, &body).await;
            assert!(st == 200 || st == 422, "{ep}: {res}");
            if st == 200 {
                assert_eq!(res["avoid"]["used"], json!([]), "{ep}: {res}");
            }
        }
        // /v1/transit and /v1/journey also validate polygon + hard avoid cleanly (direct call since fixture has no timetable).
        let t_body: crate::transit::TransitBody = crate::street::read(json!({
            "from": ta, "to": tb,
            "avoid": [{"id": "bad", "polygon": [[0, 0], [0.2, 0.2], [0.2, 0], [0, 0.2]]}]
        }))
        .unwrap();
        assert_eq!(tg.transit(&t_body).unwrap_err().code, "bad_request");
        let j_body: crate::journey::Body = serde_json::from_value(json!({
            "from": ta, "to": tb, "modes": ["share"],
            "avoid": [{"id": "bad", "polygon": [[0, 0], [0.2, 0.2], [0.2, 0], [0, 0.2]]}]
        }))
        .unwrap();
        assert_eq!(
            tg.share_journey::<false>(&j_body, &sidewinder_core::search::SearchControl::request())
                .unwrap_err()
                .code,
            "bad_request"
        );
    }

    #[tokio::test]
    async fn zero_touch_server_route_uses_tt_for_off_route_avoid_and_avoid_tolls() {
        use sidewinder_core::car::{CAR_TOLL, CarWay};
        use sidewinder_core::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, turn_table, weights};
        use sidewinder_core::test_support::Network;

        // Simple 2-corridor network: south corridor (0-1-2, free) and north corridor (0-3-2, toll + far off-route).
        let mut nodes = vec![[0, 0], [10000, 0], [20000, 0], [10000, 8000]];
        for k in 0..210 {
            nodes.push([-(k + 1) * 500, 0]);
        }
        let mut n = Network::new(&nodes);
        n.edge(0, 1); // 0
        n.edge(1, 2); // 1
        n.edge(0, 3); // 2 (north toll spur)
        n.edge(3, 2); // 3 (north toll spur)
        for k in 0..209 {
            n.edge(4 + k, 5 + k);
        }
        n.edge(0, 4);
        let mut built = n.build();
        let mut car_ways: Vec<CarWay> = (0..built.n_ways())
            .map(|_| CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            })
            .collect();
        let toll_way = built.edge_way(2) as usize;
        car_ways[toll_way].flags = CAR_TOLL;
        built.car_ways = Box::leak(car_ways.into_boxed_slice());
        let g: &'static Graph = Box::leak(Box::new(built));

        let dir = std::env::temp_dir().join(format!("sw-zt-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let j = Junctions::of(g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();
        let hier_path = dir.join("zt.swmap.hier");
        h.write(&hier_path, &json!({"graph": sidewinder_core::hierarchy::stamp_of(g)})).unwrap();
        for name in ["direct", "car"] {
            let p = Params::builtin(name, None).unwrap();
            let wp = weights::Profile::of(g, name, &p);
            let wc = weights::customize(g, &h, &down, &wp);
            weights::write(&weights::path_for(&hier_path, &wp), g, &id, &wp, &wc, &json!({})).unwrap();
            let tp = turn_table::Profile::of(g, name, &p).unwrap();
            let tc = turn_table::customize(g, &h, &down, &tp);
            turn_table::write(&turn_table::path_for(&hier_path, &tp), g, &id, &tp, &tc, &json!({})).unwrap();
        }
        let pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&hier_path, g).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let map = Map::new(g).with_hierarchy(Some(pool));
        let app = Arc::new(App::of(map));

        let (a, b) = ([0.0005, 0.0], [0.0015, 0.0]);
        let off_poly = json!([[0.0008, 0.0006], [0.0012, 0.0006], [0.0012, 0.0010], [0.0008, 0.0010]]);

        // 1. Bike direct + off-route hard avoid polygon -> certified TT hit (`used == 1`).
        let (st, res) = post(
            &app,
            "route",
            &json!({"waypoints": [a, b], "mode": "bike", "profile": "direct",
                "avoid": [{"id": "north", "polygon": off_poly, "hard": true}]}),
        )
        .await;
        assert_eq!(st, 200, "{res}");
        assert_eq!(app.telemetry.snapshot().turn_table.bike.used, 1);

        // 2. Car fastest + avoidTolls (toll-free south corridor) -> certified TT hit (`used == 1`).
        let (st, res) = post(
            &app,
            "route",
            &json!({"waypoints": [a, b], "mode": "car", "profile": "fastest", "modifiers": {"avoidTolls": true}}),
        )
        .await;
        assert_eq!(st, 200, "{res}");
        assert_eq!(app.telemetry.snapshot().turn_table.car.used, 1);
    }
}
