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
    point: [f64; 2],
    #[serde(default = "radius")]
    radius: f64,
    /// Seconds on an ideal street, like a turn's price.
    #[serde(default = "penalty", rename = "penalty")]
    penalty_seconds: f64,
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
fn optional_mode<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Mode>, D::Error> {
    Mode::deserialize(d).map(Some)
}
fn radius() -> f64 {
    15.0
}
fn penalty() -> f64 {
    120.0
}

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
    for e in entries {
        if !(1..=64).contains(&e.id.chars().count()) {
            return Err("each heads-up needs an id of 1 to 64 characters.");
        }
        if !(-180.0..=180.0).contains(&e.point[0]) || !(-90.0..=90.0).contains(&e.point[1]) {
            return Err("a heads-up point must be [longitude, latitude] on Earth.");
        }
        if !(1.0..=50.0).contains(&e.radius) {
            return Err("a heads-up radius must be 1 to 50 metres.");
        }
        if !(0.0..=3600.0).contains(&e.penalty_seconds) {
            return Err("a heads-up penalty must be 0 to 3600 seconds.");
        }
    }
    Ok(())
}

pub(super) struct Resolved {
    pub metric: Arc<Metric<'static>>,
    // Entry order is request order, including ignored and zero-cost entries.
    edges: Vec<Vec<u32>>,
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

    pub(super) fn resolve(&self, map: &Map, p: &Params) -> Resolved {
        self.resolve_with(map, p, false)
    }

    /// As `resolve`, for `/v1/route`: where the map opens private streets at
    /// a trip's ends, a heads-up on one inside a gate matches it too.
    pub(super) fn resolve_for_route(&self, map: &Map, p: &Params) -> Resolved {
        self.resolve_with(map, p, true)
    }

    fn resolve_with(&self, map: &Map, p: &Params, private_streets: bool) -> Resolved {
        let base = map.metric(p);
        let Some(entries) = &self.0 else {
            return Resolved {
                metric: base,
                edges: Vec::new(),
            };
        };
        let edges: Vec<Vec<u32>> = entries
            .iter()
            .map(|e| {
                let applies = e.mode.as_ref().is_none_or(|mode| match mode {
                    Mode::Car => p.is_car(),
                    Mode::Walk => p.foot,
                    Mode::Bike => !p.foot && !p.is_car(),
                });
                if !applies {
                    return Vec::new();
                }
                match private_streets.then(|| map.opened(&base)).flatten() {
                    Some(opened) => map.snapper.within_radius(map.g, &opened, e.point, e.radius),
                    None => map.snapper.within_radius(map.g, &base, e.point, e.radius),
                }
            })
            .collect();
        let penalties: Vec<_> = entries
            .iter()
            .zip(&edges)
            .filter(|(e, _)| e.penalty_seconds > 0.0)
            .flat_map(|(e, edges)| edges.iter().map(move |&edge| (edge, e.penalty_seconds as f32)))
            .collect();
        let metric = if penalties.is_empty() {
            base
        } else {
            Arc::new(base.with_overlay(Arc::new(Overlay::new(penalties))))
        };
        Resolved { metric, edges }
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
                    0 => e.point[0] = value,
                    1 => e.point[1] = value,
                    2 => e.radius = value,
                    _ => e.penalty_seconds = value,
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
}
