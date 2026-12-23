//! `POST /v1/snap`: a map tap placed on a nearby usable street or path.

use crate::admission::run;
use crate::{App, NOT_A_POINT, NOT_NEAR, Problem, off_map, point, read_body, street};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_core::snap::{DEFAULT_HEADING_TOLERANCE_DEG, HeadingFilter, SnapKind, matched_bearing};
use std::sync::Arc;
use std::time::Instant;

/// A manually placed point, kept close to the visible street or path.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SnapBody {
    pub point: Vec<f64>,
    pub max_distance: f64,
    #[serde(default)]
    pub kind: Option<SnapKind>,
    #[serde(default, deserialize_with = "optional_f64")]
    pub heading: Option<f64>,
    #[serde(default, deserialize_with = "optional_f64")]
    pub heading_tolerance: Option<f64>,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

fn optional_f64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}

crate::street_request! { SnapBody => Snap }

pub(crate) fn parse_heading(heading: Option<f64>, tolerance: Option<f64>) -> Result<Option<HeadingFilter>, Problem> {
    match (heading, tolerance) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(Problem::bad("headingTolerance requires heading.")),
        (Some(h), tol) => {
            if !h.is_finite() || !(0.0..360.0).contains(&h) {
                return Err(Problem::bad("heading is a number of degrees from 0 (inclusive) to 360 (exclusive)."));
            }
            let tolerance = tol.unwrap_or(DEFAULT_HEADING_TOLERANCE_DEG);
            if !tolerance.is_finite() || tolerance <= 0.0 || tolerance > 180.0 {
                return Err(Problem::bad("headingTolerance is a number of degrees greater than 0 and at most 180."));
            }
            Ok(Some(HeadingFilter { heading: h, tolerance }))
        }
    }
}

impl App {
    /// POST /v1/snap: resolve a map tap before a client commits its waypoint.
    pub fn snap(&self, body: &SnapBody) -> Result<Value, Problem> {
        let started = Instant::now();
        if body.point.len() != 2 {
            return Err(Problem::bad(NOT_A_POINT));
        }
        let point = point(&body.point)?;
        if !body.max_distance.is_finite() || body.max_distance <= 0.0 || body.max_distance > 50.0 {
            return Err(Problem::bad("maxDistance is a number of metres greater than 0 and at most 50."));
        }
        let heading = parse_heading(body.heading, body.heading_tolerance)?;
        let params = body.street().params.clone();
        let map = self.plan(&[point])?.into_iter().next().ok_or_else(off_map)?;
        if params.is_car() && map.g.car_ways.is_empty() {
            return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
        }
        let metric = map.metric(&params);
        let opened = map.opened(&metric);
        let snap_m = opened.as_ref().unwrap_or(&*metric);
        let snap = map.snapper.snap_kind_with_heading(map.g, snap_m, point, body.max_distance, body.kind, heading);
        // The index uses a local planar distance; the public bound and
        // reported distance use metres on Earth, even at high latitudes.
        let snap = snap.filter(|s| graph::haversine(point, s.point) <= body.max_distance);
        match snap {
            Some(snap) => {
                let mut out = json!({
                    "point": snap.point,
                    "distance": graph::haversine(point, snap.point),
                    "attribution": *sidewinder_core::credit::MAP,
                    "meta": self.meta(started, None, &[map]),
                });
                if heading.is_some()
                    && let Some(b) = matched_bearing(map.g, snap_m, &snap, heading)
                {
                    out["bearing"] = json!(b);
                }
                Ok(out)
            }
            None => Err(Problem::new(422, "not_near", NOT_NEAR)),
        }
    }
}

pub(crate) async fn snap_handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let (body, mut uses): (SnapBody, Vec<crate::gates::Capability>) = match read_body(&app, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    if street.mode == "car" {
        match crate::gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if let Err(r) = crate::gates::check(&app, &grant, &uses) {
        return *r;
    }
    let what = street::log_line("snap", &street, 1);
    run(app, what, move |app, _| app.snap(&body).map(|out| street::with_profile(app, out, &street))).await
}
