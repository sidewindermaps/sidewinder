//! `POST /v1/compare`: plan two route specs over shared waypoints and return
//! both shaped routes alongside a structured, measured `comparison`.

use crate::admission::{JsonBytes, before_search, queue_started, run_within_limits_bytes};
use crate::cues::{Cue, Cues};
use crate::customizer::CustomizeAccess;
use crate::gates::Capability;
use crate::shape::{Attribution, GeometryFormat, Leg, RouteAnswer, ShapeOptions, ShapedMeta, shape_legs_full};
use crate::{App, Avoid, DISCONNECTED_MAPS, Map, Problem, QUEUE_WAIT, Waypoint, cues, gates, pass_by, profiles, refs, street};
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidewinder_core::compare::{self, RouteComparison};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::plan;
use sidewinder_core::preferences::Resolved;
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, Snap};
use sidewinder_core::summary::SummaryLeg;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

fn default_true() -> bool {
    true
}

/// One route specification inside `POST /v1/compare` (`baseline` or `candidate`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CompareSpec {
    /// Walking sides: absent keeps the model's default (on for walks).
    #[serde(default)]
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Avoid,
    /// The street choice, resolved (`compare::read`).
    #[serde(skip)]
    pub street: Option<Resolved>,
}

impl CompareSpec {
    /// The resolved street choice for this route spec.
    pub fn street(&self) -> &Resolved {
        street::of(&self.street)
    }
}

/// Request body for `POST /v1/compare`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CompareBody {
    pub waypoints: Vec<Waypoint>,
    #[serde(default)]
    pub park_names: bool,
    #[serde(default)]
    pub ramp_crossings: bool,
    /// Output geometry format: `"geojson"` (default), `"polyline"`, or `"polyline6"`.
    #[serde(default)]
    pub geometry: GeometryFormat,
    /// Include turn-by-turn steps (default `true`).
    #[serde(default = "default_true")]
    pub steps: bool,
    /// Include street-class and traffic spans (default `true`).
    #[serde(default = "default_true")]
    pub classes: bool,
    /// Include bike infrastructure spans (default `true`).
    #[serde(default = "default_true")]
    pub infra: bool,
    /// Include busy crossings and turns across busy traffic (default `true`).
    #[serde(default = "default_true")]
    pub crossings: bool,
    /// Include standardized measured route `summary` on each route (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    /// Include opt-in cost-model `explanation` on each route (default `false`).
    #[serde(default)]
    pub explain: bool,
    /// What the turn steps say beside a direction (`cues`).
    #[serde(default)]
    pub cues: Vec<Cue>,
    #[serde(skip)]
    pub baseline: Option<CompareSpec>,
    #[serde(skip)]
    pub candidate: Option<CompareSpec>,
    /// Populated only when cross-mode `ref` stops resolve differently for `candidate`.
    #[serde(skip)]
    pub candidate_waypoints: Option<Vec<Waypoint>>,
    #[serde(skip)]
    pub customize: CustomizeAccess,
    #[serde(skip)]
    pub customize_tt: CustomizeAccess,
}

impl CompareBody {
    pub fn baseline(&self) -> &CompareSpec {
        self.baseline.as_ref().expect("compare body read via compare::read")
    }

    pub fn candidate(&self) -> &CompareSpec {
        self.candidate.as_ref().expect("compare body read via compare::read")
    }
}

/// Parse and strictly validate a `POST /v1/compare` JSON body.
pub fn read(body: Value) -> Result<CompareBody, Problem> {
    read_tuned(body, None)
}

pub(crate) fn read_tuned(body: Value, walk: Option<&HashMap<String, Params>>) -> Result<CompareBody, Problem> {
    let Value::Object(mut v) = body else {
        return Err(Problem::bad("Couldn't read that request: it isn't a JSON object."));
    };
    let read_spec = |v: &mut serde_json::Map<String, Value>, key: &str| -> Result<CompareSpec, Problem> {
        let Some(raw) = v.remove(key) else {
            return Err(Problem::bad(format!("A compare request requires `{key}`.")));
        };
        let Value::Object(mut obj) = raw else {
            return Err(Problem::bad(format!("{key} must be a JSON object.")));
        };
        let resolved = street::choice(&mut obj, street::Endpoint::Compare, walk)?;
        let mut spec: CompareSpec = street::fields(Value::Object(obj), "compare")?;
        spec.street = Some(resolved);
        Ok(spec)
    };
    let baseline = read_spec(&mut v, "baseline")?;
    let candidate = read_spec(&mut v, "candidate")?;
    let mut parsed: CompareBody = street::fields(Value::Object(v), "compare")?;
    parsed.baseline = Some(baseline);
    parsed.candidate = Some(candidate);
    Ok(parsed)
}

pub(crate) struct CompareRefs {
    pub baseline: refs::Refs,
    pub candidate: Option<refs::Refs>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompareAnswer<'a> {
    attribution: Attribution,
    baseline: RouteAnswer<'a>,
    candidate: RouteAnswer<'a>,
    comparison: RouteComparison,
    meta: ShapedMeta<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refs: Option<&'a [Value]>,
}

struct RoutedSpec {
    params: Params,
    routes: Vec<Route>,
    metrics: Vec<Arc<Metric<'static>>>,
    outcomes: Vec<Vec<pass_by::Outcome>>,
    /// Snaps before any `off_islands` relocation, safe to share across compatible specs.
    initial_ends: Vec<(Snap, Snap)>,
    relocated_island: bool,
    resolved_avoid: HashMap<usize, crate::avoid::Resolved>,
    settled: usize,
    cap_skipped: bool,
}

fn notify_customizer(customize: CustomizeAccess, map: &Map, p: &Params, public_hit_recorded: &mut Vec<*const Map>) {
    match customize {
        CustomizeAccess::Off => {}
        CustomizeAccess::Internal => {
            map.prepare(p);
        }
        CustomizeAccess::Public => {
            let ptr = map as *const Map;
            if !public_hit_recorded.contains(&ptr) {
                public_hit_recorded.push(ptr);
                map.record_public_hit(p);
            }
        }
    }
}

struct SnapReuse<'a> {
    params: &'a Params,
    avoid: &'a Avoid,
    ends: &'a [(Snap, Snap)],
}

fn can_reuse_snaps(reuse: &SnapReuse<'_>, cand_p: &Params, cand_avoid: &Avoid, metrics: &[Arc<Metric<'static>>]) -> bool {
    if reuse.params.is_car() != cand_p.is_car()
        || reuse.params.foot != cand_p.foot
        || reuse.params.alleycat != cand_p.alleycat
        || reuse.params.sides != cand_p.sides
        || !reuse.avoid.is_empty()
        || !cand_avoid.is_empty()
    {
        return false;
    }
    metrics
        .iter()
        .zip(reuse.ends)
        .all(|(m, (a, b))| (m.usable(a.edge * 2) || m.usable(a.edge * 2 + 1)) && (m.usable(b.edge * 2) || m.usable(b.edge * 2 + 1)))
}

fn same_ref_access(a: &Params, b: &Params) -> bool {
    a.is_car() == b.is_car() && a.foot == b.foot && a.alleycat == b.alleycat && a.sides == b.sides && a.step_free == b.step_free && a.cargo == b.cargo
}

impl App {
    /// POST /v1/compare.
    pub fn compare(&self, body: &CompareBody) -> Result<Value, Problem> {
        self.compare_controlled(body, &SearchControl::request())
    }

    pub(crate) fn compare_controlled(&self, body: &CompareBody, control: &SearchControl) -> Result<Value, Problem> {
        self.compare_run(body, control, None, false, |answer| Ok(serde_json::to_value(answer).expect("compare answer")))
    }

    pub(crate) fn compare_bytes(&self, body: &CompareBody, control: &SearchControl, refs: Option<&CompareRefs>) -> Result<JsonBytes, Problem> {
        self.compare_run(body, control, refs, true, |answer| {
            let mut buf = Vec::with_capacity(answer.baseline.estimated_json_bytes() + answer.candidate.estimated_json_bytes() + 2048);
            serde_json::to_writer(&mut buf, answer).map_err(|_| Problem::new(500, "internal", "Couldn't compare those routes. Try again in a moment."))?;
            Ok(JsonBytes {
                bytes: buf,
                distance: Some(answer.baseline.distance.max(answer.candidate.distance)),
                work: answer.meta.work,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn route_spec<'a>(
        &'a self,
        spec: &CompareSpec,
        points: &[[f64; 2]],
        headings: &[Option<sidewinder_core::snap::HeadingFilter>],
        pass_bys: &[pass_by::PassBy],
        plan: &[&'a Map],
        control: &SearchControl,
        drive_budget: Option<&SearchControl>,
        customize: CustomizeAccess,
        customize_tt: CustomizeAccess,
        public_hit_recorded: &mut Vec<*const Map>,
        tt_hit_recorded: &mut Vec<*const Map>,
        reuse_from: Option<&SnapReuse<'_>>,
    ) -> Result<RoutedSpec, Problem> {
        let mut p = spec.street().params.clone();
        if spec.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = spec.sides {
            p.sides = sides;
        }
        pass_by::refuse_drive(pass_bys, p.is_car())?;

        let mut resolved_avoid = HashMap::new();
        for &map in plan {
            let key = map as *const Map as usize;
            if let std::collections::hash_map::Entry::Vacant(e) = resolved_avoid.entry(key) {
                e.insert(spec.avoid.resolve_for_route_controlled(map, &p, control)?);
            }
        }
        let metrics: Vec<Arc<Metric<'static>>> = plan.iter().map(|&map| resolved_avoid[&(map as *const Map as usize)].metric.clone()).collect();

        let mut ends: Vec<(Snap, Snap)> = match reuse_from {
            Some(reuse) if can_reuse_snaps(reuse, &p, &spec.avoid, &metrics) => reuse.ends.to_vec(),
            _ => {
                let mut ends: Vec<(Snap, Snap)> = Vec::with_capacity(plan.len());
                for (i, w) in points.windows(2).enumerate() {
                    let (map, m) = (plan[i], &metrics[i]);
                    let a = match ends.last() {
                        Some(&(_, b)) if std::ptr::eq(plan[i - 1], map) => b,
                        _ => map.snap_point_heading(m, w[0], headings[i])?,
                    };
                    if let Some(&(_, previous)) = ends.last()
                        && !std::ptr::eq(plan[i - 1].g, map.g)
                        && graph::haversine(previous.point, a.point) > 50.0
                    {
                        return Err(Problem::new(422, "disconnected_maps", DISCONNECTED_MAPS));
                    }
                    ends.push((a, map.snap_point_heading(m, w[1], headings[i + 1])?));
                }
                ends
            }
        };
        let initial_ends = ends.clone();
        let mut relocated_island = false;

        if customize_tt != CustomizeAccess::Off {
            let origin = match customize_tt {
                CustomizeAccess::Internal => crate::customizer::Origin::Internal,
                CustomizeAccess::Public => crate::customizer::Origin::Public,
                CustomizeAccess::Off => unreachable!(),
            };
            for &map in plan {
                let ptr = map as *const Map;
                if !tt_hit_recorded.contains(&ptr) {
                    tt_hit_recorded.push(ptr);
                    map.record_tt_auto_hit(&p, origin);
                }
            }
        }

        let mut routes = Vec::with_capacity(plan.len());
        let mut final_metrics = Vec::with_capacity(plan.len());
        let mut outcomes = Vec::with_capacity(plan.len());

        for i in 0..plan.len() {
            let (map, m) = (plan[i], &metrics[i]);
            let mut leg = control.leg_of(if p.is_car() { drive_budget } else { None });
            let (a, b) = ends[i];
            if profiles::preparing_leg(map, &m.p, a.point, b.point) {
                leg.max_settled = leg.max_settled.max(profiles::PREPARING_SETTLED);
                notify_customizer(customize, map, &m.p, public_hit_recorded);
            }
            let passing: Vec<&pass_by::PassBy> = pass_bys.iter().filter(|x| x.leg == i).collect();
            let search = |a: &Snap, b: &Snap| {
                let leg_metric = map.leg_metric(m, a, b);
                let (found, first) = if passing.is_empty() {
                    let (found, ladder) = map.search_capped_with(&leg_metric, a, b, &leg, None, usize::MAX);
                    (found.map(|(r, m)| (r, m, Vec::new())), ladder.first)
                } else {
                    map.search_passing_counted(&leg_metric, a, b, &leg, &passing, pass_by::PASS_WORK)
                };
                (found, leg_metric, first)
            };
            let (mut found, mut _leg_metric, mut first) = search(&a, &b);
            if matches!(&found, Err(e) if e.code == "no_route") && !m.is_car() {
                let move_a = i == 0 || !std::ptr::eq(plan[i - 1], map);
                let opened = map.opened(m);
                if let Some((na, nb)) =
                    map.snapper
                        .off_islands_with_heading(map.g, opened.as_ref().unwrap_or(m), &_leg_metric, &a, &b, move_a, headings[i], headings[i + 1])
                    && let (again @ Ok(_), again_metric, again_first) = search(&na, &nb)
                {
                    (found, _leg_metric) = (again, again_metric);
                    first = first.max(again_first);
                    ends[i] = (na, nb);
                    relocated_island = true;
                    if i + 1 < plan.len() && std::ptr::eq(plan[i + 1], map) {
                        ends[i + 1].0 = nb;
                    }
                }
            }
            if customize != CustomizeAccess::Off && profiles::costly_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first) {
                notify_customizer(customize, map, &m.p, public_hit_recorded);
            }
            profiles::log_long_leg(map, &m.p, ends[i].0.point, ends[i].1.point, first);
            let (r, m_out, o) = found?;
            routes.push(r);
            final_metrics.push(m_out);
            outcomes.push(o);
        }

        let settled = routes.iter().map(|r| r.settled).sum();
        let cap_skipped = routes.iter().any(|r| r.cap_skipped);
        Ok(RoutedSpec {
            params: p,
            routes,
            metrics: final_metrics,
            outcomes,
            initial_ends,
            relocated_island,
            resolved_avoid,
            settled,
            cap_skipped,
        })
    }

    fn plan_for_spec<'a>(&'a self, points: &[[f64; 2]], p: &Params) -> Result<Vec<&'a Map>, Problem> {
        let far = |i: usize| p.is_car() && plan::car_leg_too_far(points[i], points[i + 1]);
        let plan = match self.plan(points) {
            Err(_) if (0..points.len() - 1).any(far) => {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            plan => plan?,
        };
        if p.is_car() {
            if (0..points.len() - 1).any(|i| plan::car_leg_too_far(points[i], points[i + 1]) && !plan[i].drives_far(p)) {
                return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
            }
            if plan.iter().any(|map| map.g.car_ways.is_empty()) {
                return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
            }
        }
        Ok(plan)
    }

    fn compare_run<T>(
        &self,
        body: &CompareBody,
        control: &SearchControl,
        compare_refs: Option<&CompareRefs>,
        with_profiles: bool,
        finish: impl FnOnce(&CompareAnswer<'_>) -> Result<T, Problem>,
    ) -> Result<T, Problem> {
        let started = Instant::now();
        let read_a = pass_by::read(&body.waypoints, crate::route::MAX_POINTS)?;
        let (points_a, headings_a, mut pass_bys_a) = (read_a.stops, read_a.headings, read_a.passes);
        let (points_b, headings_b, mut pass_bys_b, distinct_waypoints) = match &body.candidate_waypoints {
            Some(wps) => {
                let read_b = pass_by::read(wps, crate::route::MAX_POINTS)?;
                (read_b.stops, read_b.headings, read_b.passes, true)
            }
            None => (points_a.clone(), headings_a.clone(), pass_bys_a.clone(), false),
        };
        let baseline_spec = body.baseline();
        let candidate_spec = body.candidate();
        let base_p = &baseline_spec.street().params;
        let cand_p = &candidate_spec.street().params;

        let cues = Cues::of(&body.cues);
        cues::refuse(base_p.is_car() || cand_p.is_car(), cues)?;
        if !body.steps && !body.cues.is_empty() {
            return Err(Problem::bad("cues requires steps: true."));
        }
        if !body.crossings && body.ramp_crossings {
            return Err(Problem::bad("rampCrossings requires crossings: true."));
        }
        if baseline_spec.sides == Some(true) && !base_p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if candidate_spec.sides == Some(true) && !cand_p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        pass_by::refuse_drive(&pass_bys_a, base_p.is_car())?;
        pass_by::refuse_drive(&pass_bys_b, cand_p.is_car())?;

        if let Some(source) = &self.place_source {
            for pb in pass_bys_a.iter_mut().chain(pass_bys_b.iter_mut()) {
                if let Some(asked) = &pb.place
                    && let Some((point, polygons)) = source.outline(pb.point, asked)
                {
                    pb.outline = crate::pass_places::Outline::new(point, polygons).map(Arc::new);
                }
            }
        }

        let plan_a = self.plan_for_spec(&points_a, base_p)?;
        let plan_b = if distinct_waypoints {
            self.plan_for_spec(&points_b, cand_p)?
        } else {
            if cand_p.is_car() {
                if (0..points_a.len() - 1).any(|i| plan::car_leg_too_far(points_a[i], points_a[i + 1]) && !plan_a[i].drives_far(cand_p)) {
                    return Err(Problem::new(400, "too_far", sidewinder_core::car::TOO_FAR));
                }
                if plan_a.iter().any(|map| map.g.car_ways.is_empty()) {
                    return Err(Problem::new(422, "off_map", sidewinder_core::car::NO_DRIVING));
                }
            }
            plan_a.clone()
        };
        street::validate_character_on_maps(&baseline_spec.street().custom_char, &plan_a)?;
        street::validate_character_on_maps(&candidate_spec.street().custom_char, &plan_b)?;

        // Both specs share one car work allowance (capped at car::REQUEST_WORK
        // and any tighter caller budget) and shared customizer hit tracking.
        let any_car = base_p.is_car() || cand_p.is_car();
        let drive = any_car.then(|| control.shared(sidewinder_core::car::REQUEST_WORK.min(control.work.remaining())));
        let mut public_hit_recorded: Vec<*const Map> = Vec::new();
        let mut tt_hit_recorded: Vec<*const Map> = Vec::new();

        let routed_a = self.route_spec(
            baseline_spec,
            &points_a,
            &headings_a,
            &pass_bys_a,
            &plan_a,
            control,
            drive.as_ref(),
            body.customize,
            body.customize_tt,
            &mut public_hit_recorded,
            &mut tt_hit_recorded,
            None,
        )?;
        let reuse = (!distinct_waypoints && !routed_a.relocated_island).then(|| SnapReuse {
            params: &routed_a.params,
            avoid: &baseline_spec.avoid,
            ends: &routed_a.initial_ends,
        });
        let routed_b = self.route_spec(
            candidate_spec,
            &points_b,
            &headings_b,
            &pass_bys_b,
            &plan_b,
            control,
            drive.as_ref(),
            body.customize,
            body.customize_tt,
            &mut public_hit_recorded,
            &mut tt_hit_recorded,
            reuse.as_ref(),
        )?;

        let opts = ShapeOptions {
            geometry: body.geometry,
            steps: body.steps,
            classes: body.classes,
            infra: body.infra,
            crossings: body.crossings,
            summary: body.summary,
            explain: body.explain,
            character_places: false,
            ramp_crossings: body.ramp_crossings,
            park_names: body.park_names,
            cues,
        };

        let legs_a: Vec<Leg> = plan_a
            .iter()
            .zip(&routed_a.metrics)
            .zip(&routed_a.routes)
            .map(|((map, m), route)| Leg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route,
            })
            .collect();
        let legs_b: Vec<Leg> = plan_b
            .iter()
            .zip(&routed_b.metrics)
            .zip(&routed_b.routes)
            .map(|((map, m), route)| Leg {
                g: map.g,
                m: m.as_ref(),
                crossings: &map.crossings,
                route,
            })
            .collect();

        let summary_legs_a: Vec<SummaryLeg<'_>> = legs_a
            .iter()
            .map(|l| SummaryLeg {
                g: l.g,
                m: l.m,
                crossings: l.crossings,
                route: l.route,
            })
            .collect();
        let summary_legs_b: Vec<SummaryLeg<'_>> = legs_b
            .iter()
            .map(|l| SummaryLeg {
                g: l.g,
                m: l.m,
                crossings: l.crossings,
                route: l.route,
            })
            .collect();

        // Pin divergence split/rejoin vertices prior to RDP simplification so
        // straight-line corridor spans never collapse even on slim responses.
        let (pins_a, pins_b) = compare::divergence_pin_indices(&summary_legs_a, &summary_legs_b);

        let mut full_a = shape_legs_full(&routed_a.params, &legs_a, opts, true, &pins_a, false, |answer, kept, _| {
            if !pass_bys_a.is_empty() {
                answer.passes = Some(pass_by::answer(&pass_bys_a, &routed_a.outcomes, &routed_a.routes, kept));
            }
        });
        let mut full_b = shape_legs_full(&routed_b.params, &legs_b, opts, true, &pins_b, false, |answer, kept, _| {
            if !pass_bys_b.is_empty() {
                answer.passes = Some(pass_by::answer(&pass_bys_b, &routed_b.outcomes, &routed_b.routes, kept));
            }
        });

        let sum_a = full_a.summary.as_ref().expect("always_compute_summary is true");
        let sum_b = full_b.summary.as_ref().expect("always_compute_summary is true");
        let mut comparison = compare::compare_legs_with_summaries(
            &summary_legs_a,
            sum_a,
            full_a.raw_crossings.as_deref(),
            &summary_legs_b,
            sum_b,
            full_b.raw_crossings.as_deref(),
        );
        comparison.remap_spans(&full_a.at, &full_b.at);

        let mut all_maps = plan_a.clone();
        if distinct_waypoints {
            all_maps.extend(plan_b.iter().copied());
        }
        let mut attribution = Attribution::Static(crate::elevation_attribution_ref(&all_maps));
        let mut meta = self.meta_typed(started, Some(routed_a.settled + routed_b.settled), &all_maps);
        if routed_a.cap_skipped || routed_b.cap_skipped {
            meta.detour_cap_skipped = Some(true);
        }

        if cues.landmark {
            if control.is_cancelled() {
                return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
            }
            let lm_a = self.landmarks_typed(&full_a.line, full_a.answer.steps.as_deref_mut().unwrap_or(&mut []), &full_a.corners);
            lm_a.apply(&mut meta, &mut attribution);
            if control.is_cancelled() {
                return Err(crate::stopped(sidewinder_core::search::SearchStopped::Cancelled));
            }
            let lm_b = self.landmarks_typed(&full_b.line, full_b.answer.steps.as_deref_mut().unwrap_or(&mut []), &full_b.corners);
            lm_b.apply(&mut meta, &mut attribution);
        }

        let resolved_a_refs: Vec<_> = plan_a
            .iter()
            .zip(&routed_a.routes)
            .map(|(&map, r)| (&routed_a.resolved_avoid[&(map as *const Map as usize)], Some(r)))
            .collect();
        let resolved_b_refs: Vec<_> = plan_b
            .iter()
            .zip(&routed_b.routes)
            .map(|(&map, r)| (&routed_b.resolved_avoid[&(map as *const Map as usize)], Some(r)))
            .collect();
        full_a.answer.avoid = baseline_spec.avoid.response(&resolved_a_refs, true);
        full_b.answer.avoid = candidate_spec.avoid.response(&resolved_b_refs, true);

        // Merge ref lookup metadata, timing, and credits into top-level meta & attribution.
        // Emit per-route `refs` on both routes, plus top-level `refs` when both share one resolution.
        let top_refs = if let Some(cr) = compare_refs {
            cr.baseline.apply_top(&mut meta, &mut attribution);
            full_a.answer.refs = Some(cr.baseline.entries());
            match &cr.candidate {
                Some(cand) => {
                    cand.apply_top(&mut meta, &mut attribution);
                    full_b.answer.refs = Some(cand.entries());
                    None
                }
                None => {
                    full_b.answer.refs = Some(cr.baseline.entries());
                    Some(cr.baseline.entries())
                }
            }
        } else {
            None
        };

        if with_profiles {
            let regions: Vec<String> = meta.maps.as_ref().into_iter().flatten().map(|m| m.region.to_string()).collect();
            full_a.answer.profile = Some(street::echo(self, baseline_spec.street(), &regions));
            full_b.answer.profile = Some(street::echo(self, candidate_spec.street(), &regions));
        }

        let answer = CompareAnswer {
            attribution,
            baseline: full_a.answer,
            candidate: full_b.answer,
            comparison,
            meta,
            refs: top_refs,
        };
        finish(&answer)
    }
}

pub(crate) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let raw = match crate::json_body(body) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let mut uses = gates::street_uses_in(&raw, &["baseline", "candidate"]);
    let mut body = match read_tuned(raw, app.walk_params.as_ref()) {
        Ok(b) => b,
        Err(p) => return crate::answer(Err(p)),
    };
    let base_street = body.baseline().street().clone();
    let cand_street = body.candidate().street().clone();
    let car = base_street.mode == "car" || cand_street.mode == "car";
    if car {
        match gates::driving(&app, &grant) {
            Ok(driving) => uses.extend(driving),
            Err(r) => return *r,
        }
    }
    if body.waypoints.iter().any(|w| matches!(w, Waypoint::Object(o) if o.pass)) {
        uses.push(Capability::PASS_BY);
    }
    if app.place_source.is_some() && Cues::of(&body.cues).landmark && !uses.contains(&Capability::PLACES) {
        uses.push(Capability::PLACES);
    }
    let what = format!(
        "compare {}/{} vs {}/{} {} items",
        base_street.mode,
        base_street.start,
        cand_street.mode,
        cand_street.start,
        body.waypoints.len()
    );
    let compare_refs = if refs::asked(&body.waypoints).next().is_some() {
        let more = match app.ref_uses(&body.waypoints) {
            Ok(more) => more,
            Err(p) => return refs::refused(&what, p),
        };
        for c in more {
            if !uses.contains(&c) {
                uses.push(c);
            }
        }
        if let Err(r) = gates::check(&app, &grant, &uses) {
            return *r;
        }
        let mut base_p = base_street.params.clone();
        if let Some(sides) = body.baseline().sides {
            base_p.sides = sides;
        }
        let mut cand_p = cand_street.params.clone();
        if let Some(sides) = body.candidate().sides {
            cand_p.sides = sides;
        }
        let separate_cand = !same_ref_access(&base_p, &cand_p);
        let looking = app.clone();
        let resolved = before_search(move || {
            let mut cand_wps = separate_cand.then(|| body.waypoints.clone());
            let base_res = looking.resolve_refs(&mut body.waypoints, &base_p);
            match base_res {
                Err(p) => (body, Err(p)),
                Ok(base_r) => {
                    if let Some(mut cw) = cand_wps.take() {
                        match looking.resolve_refs(&mut cw, &cand_p) {
                            Ok(cand_r) => {
                                body.candidate_waypoints = Some(cw);
                                (
                                    body,
                                    Ok(CompareRefs {
                                        baseline: base_r,
                                        candidate: Some(cand_r),
                                    }),
                                )
                            }
                            Err(p) => (body, Err(p)),
                        }
                    } else {
                        (
                            body,
                            Ok(CompareRefs {
                                baseline: base_r,
                                candidate: None,
                            }),
                        )
                    }
                }
            }
        })
        .await;
        match resolved {
            Some((read, Ok(cr))) => {
                body = read;
                Some(cr)
            }
            Some((_, Err(p))) => return refs::refused(&what, p),
            None => return refs::refused(&what, refs::fault()),
        }
    } else {
        None
    };
    let collect_stops = |wps: &[Waypoint]| -> Vec<[f64; 2]> {
        wps.iter()
            .filter(|w| !matches!(w, Waypoint::Object(o) if o.pass))
            .filter_map(|w| crate::point(w.coords()).ok())
            .collect()
    };
    let base_stops = collect_stops(&body.waypoints);
    let cand_stops = body.candidate_waypoints.as_deref().map_or_else(|| base_stops.clone(), collect_stops);
    if gates::long_leg(&base_stops, &base_street.params) || gates::long_leg(&cand_stops, &cand_street.params) {
        uses.push(Capability::LONG_TRIPS);
    }
    if let Err(r) = gates::check(&app, &grant, &uses) {
        return *r;
    }
    body.customize = crate::profiles::customize_access(&app, &grant);
    body.customize_tt = crate::profiles::customize_tt_auto_access(&app, &grant);
    run_within_limits_bytes(app, what, queue_started(), QUEUE_WAIT, car, move |app, control| {
        app.compare_bytes(&body, control, compare_refs.as_ref())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::fixture_graph;
    use serde_json::json;
    use sidewinder_core::search::WorkBudget;

    #[test]
    fn compare_car_vs_car_honors_single_shared_work_budget() {
        let app = App::new(fixture_graph());
        let body = read(json!({
            "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
            "baseline": {"mode": "car", "profile": "fastest"},
            "candidate": {"mode": "car", "profile": "fewer-turns"}
        }))
        .unwrap();
        let full = app.compare(&body).unwrap();
        let total_work = full["meta"]["work"].as_u64().unwrap() as usize;
        assert!(total_work >= 20, "expected meaningful car search work: {total_work}");

        let limit = total_work / 2;
        let control = SearchControl {
            work: Arc::new(WorkBudget::new(limit)),
            ..SearchControl::default()
        };
        let err = app.compare_controlled(&body, &control).unwrap_err();
        assert_eq!(err.code, "search_exhausted");
        assert!(
            control.work.used() <= limit,
            "shared car budget exceeded: used {} > limit {}",
            control.work.used(),
            limit
        );
    }
}
