//! `POST /v1/annotate`: the bike infrastructure and busy crossings along a
//! line drawn on streets, told as a route answer tells them (docs/API.md).
//!
//! The line is matched onto one map (`sidewinder_core::matching`); each
//! matched run is shaped by `shape_legs`, the code every route answer goes
//! through, and its answer's indices are moved onto the input line. Opt-in
//! `audit` emits ranked hazard hotspots and opt-in `repair` searches for calm
//! local bypasses (`sidewinder_core::audit`).

use super::*;
use crate::admission::run;
use crate::shape::{GeometryFormat, ShapeOptions, round5, shape_legs_full};
use axum::extract::State;
use serde::{Deserialize, Deserializer, de::Error as _};
use sidewinder_core::audit::{self, AuditCrossing, AuditOptions, RepairOptions};
use sidewinder_core::graph;
use sidewinder_core::matching::{self, Run};
use sidewinder_core::search::{Search, SearchControl};
use sidewinder_core::summary::{self, SummaryLeg};

/// The most points a line may have, and the longest it may be.
pub const MAX_LINE_POINTS: usize = 10_000;
pub const MAX_LINE_M: f64 = 300_000.0;

fn default_true() -> bool {
    true
}

fn optional_usize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

fn optional_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(d).map(Some)
}

fn optional_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

fn optional_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

fn optional_geometry<'de, D: Deserializer<'de>>(d: D) -> Result<Option<GeometryFormat>, D::Error> {
    GeometryFormat::deserialize(d).map(Some)
}

/// Opt-in `audit` option: `false` (default), `true`, or `{ maxHotspots?: 1..=20 }`.
#[derive(Clone, Debug)]
pub struct AuditOption {
    pub enabled: bool,
    pub max_hotspots: usize,
}

impl Default for AuditOption {
    fn default() -> Self {
        Self {
            enabled: false,
            max_hotspots: audit::DEFAULT_MAX_HOTSPOTS,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AuditConfig {
    #[serde(default, deserialize_with = "optional_usize")]
    max_hotspots: Option<usize>,
}

impl<'de> Deserialize<'de> for AuditOption {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        match v {
            Value::Bool(enabled) => Ok(Self {
                enabled,
                max_hotspots: audit::DEFAULT_MAX_HOTSPOTS,
            }),
            Value::Object(_) => {
                let cfg: AuditConfig = serde_json::from_value(v).map_err(D::Error::custom)?;
                let max_hotspots = cfg.max_hotspots.unwrap_or(audit::DEFAULT_MAX_HOTSPOTS);
                if !(1..=audit::MAX_HOTSPOTS_CAP).contains(&max_hotspots) {
                    return Err(D::Error::custom("audit.maxHotspots must be an integer from 1 to 20."));
                }
                Ok(Self { enabled: true, max_hotspots })
            }
            _ => Err(D::Error::custom("audit is true, false, or an object like {\"maxHotspots\": 10}.")),
        }
    }
}

/// Opt-in `repair` option: `false` (default), `true`, or `{ maxFixes?, maxExtraDuration?, maxFixExtraDuration?, profile?, geometry?, steps? }`.
#[derive(Clone, Debug)]
pub struct RepairOption {
    pub enabled: bool,
    pub max_fixes: usize,
    pub max_extra_duration: f64,
    pub max_fix_extra_duration: f64,
    pub profile: Option<String>,
    pub geometry: GeometryFormat,
    pub steps: bool,
}

impl Default for RepairOption {
    fn default() -> Self {
        Self {
            enabled: false,
            max_fixes: audit::DEFAULT_MAX_FIXES,
            max_extra_duration: audit::DEFAULT_MAX_EXTRA_DURATION_S,
            max_fix_extra_duration: audit::DEFAULT_MAX_FIX_EXTRA_DURATION_S,
            profile: None,
            geometry: GeometryFormat::Geojson,
            steps: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RepairConfig {
    #[serde(default, deserialize_with = "optional_usize")]
    max_fixes: Option<usize>,
    #[serde(default, deserialize_with = "optional_f64")]
    max_extra_duration: Option<f64>,
    #[serde(default, deserialize_with = "optional_f64")]
    max_fix_extra_duration: Option<f64>,
    #[serde(default, deserialize_with = "optional_string")]
    profile: Option<String>,
    #[serde(default, deserialize_with = "optional_geometry")]
    geometry: Option<GeometryFormat>,
    #[serde(default, deserialize_with = "optional_bool")]
    steps: Option<bool>,
}

impl<'de> Deserialize<'de> for RepairOption {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        match v {
            Value::Bool(enabled) => Ok(Self { enabled, ..Self::default() }),
            Value::Object(_) => {
                let cfg: RepairConfig = serde_json::from_value(v).map_err(D::Error::custom)?;
                let max_fixes = cfg.max_fixes.unwrap_or(audit::DEFAULT_MAX_FIXES);
                if !(1..=audit::MAX_FIXES_CAP).contains(&max_fixes) {
                    return Err(D::Error::custom("repair.maxFixes must be an integer from 1 to 5."));
                }
                let max_extra_duration = cfg.max_extra_duration.unwrap_or(audit::DEFAULT_MAX_EXTRA_DURATION_S);
                if !max_extra_duration.is_finite() || !(0.0..=audit::MAX_EXTRA_DURATION_CAP_S).contains(&max_extra_duration) {
                    return Err(D::Error::custom("repair.maxExtraDuration must be 0 to 1800 seconds."));
                }
                let max_fix_extra_duration = cfg.max_fix_extra_duration.unwrap_or(audit::DEFAULT_MAX_FIX_EXTRA_DURATION_S);
                if !max_fix_extra_duration.is_finite() || !(0.0..=audit::MAX_FIX_EXTRA_DURATION_CAP_S).contains(&max_fix_extra_duration) {
                    return Err(D::Error::custom("repair.maxFixExtraDuration must be 0 to 600 seconds."));
                }
                Ok(Self {
                    enabled: true,
                    max_fixes,
                    max_extra_duration,
                    max_fix_extra_duration,
                    profile: cfg.profile,
                    geometry: cfg.geometry.unwrap_or(GeometryFormat::Geojson),
                    steps: cfg.steps.unwrap_or(false),
                })
            }
            _ => Err(D::Error::custom(
                "repair is true, false, or an object like {\"maxFixes\": 3, \"maxExtraDuration\": 420}.",
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotateBody {
    #[serde(default, rename = "rampCrossings")]
    pub ramp_crossings: bool,
    /// Include standardized measured summary over the matched route runs (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    /// Opt-in route hazard auditing (`hotspots[]`).
    #[serde(default)]
    pub audit: AuditOption,
    /// Opt-in local bypass repair (`repairs[]`, `repairSummary`, `repairedGeometry`).
    #[serde(default)]
    pub repair: RepairOption,
    /// Optional avoid points/polygons applied when searching for repair bypasses.
    #[serde(default)]
    pub avoid: Avoid,
    /// [lng, lat] each; anything after the first two numbers is ignored.
    pub line: Vec<Vec<f64>>,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { AnnotateBody => Annotate }

/// Builds `AuditCrossing` entries aligned with `remap_group`'s crossings and
/// `shape_legs_full` / `shape_legs_kept_with_levels`'s `(raw_idx, light, level)` tuples.
pub fn audit_crossings_for_group(group_crossings: &[Value], raw_crossings: &[(usize, bool, u8)]) -> Vec<AuditCrossing> {
    group_crossings
        .iter()
        .zip(raw_crossings.iter())
        .map(|(c, &(raw_idx, light, level))| AuditCrossing {
            input_index: c["index"].as_u64().unwrap_or(0) as usize,
            raw_index: raw_idx,
            coord: [c["coord"][0].as_f64().unwrap_or(0.0), c["coord"][1].as_f64().unwrap_or(0.0)],
            street: c["street"].as_str().unwrap_or_default().to_string(),
            light,
            stop: c["stop"].as_str().map(String::from),
            kind: c["kind"].as_str().unwrap_or("cross").to_string(),
            level,
            facts: sidewinder_core::crossings::Facts {
                class: static_road_class(c["class"].as_str().unwrap_or_default()),
                lanes: c["lanes"].as_u64().map(|v| v as u16),
                maxspeed: c["maxspeed"].as_f64(),
            },
        })
        .collect()
}

fn static_road_class(s: &str) -> &'static str {
    match s {
        "motorway" => "motorway",
        "motorway_link" => "motorway_link",
        "trunk" => "trunk",
        "trunk_link" => "trunk_link",
        "primary" => "primary",
        "primary_link" => "primary_link",
        "secondary" => "secondary",
        "secondary_link" => "secondary_link",
        "tertiary" => "tertiary",
        "tertiary_link" => "tertiary_link",
        "residential" => "residential",
        "unclassified" => "unclassified",
        "service" => "service",
        "road" => "road",
        "track" => "track",
        "bridleway" => "bridleway",
        "steps" => "steps",
        "cycleway" => "cycleway",
        "path" => "path",
        "living_street" => "living_street",
        "footway" => "footway",
        "pedestrian" => "pedestrian",
        "platform" => "platform",
        "corridor" => "corridor",
        _ => "",
    }
}

fn format_geometry(coords: &[[f64; 2]], ele: &[f32], fmt: GeometryFormat) -> Value {
    match fmt {
        GeometryFormat::Geojson => {
            let has_ele = ele.iter().any(|z| z.is_finite());
            let out: Vec<Value> = if has_ele {
                let mut filled = ele.to_vec();
                let known: Vec<usize> = (0..filled.len()).filter(|&i| filled[i].is_finite()).collect();
                if let (Some(&first), Some(&last)) = (known.first(), known.last()) {
                    let first_ele = filled[first];
                    let last_ele = filled[last];
                    for slot in &mut filled[..first] {
                        *slot = first_ele;
                    }
                    for slot in &mut filled[last + 1..] {
                        *slot = last_ele;
                    }
                    let mut cum = Vec::with_capacity(coords.len());
                    cum.push(0.0f64);
                    for w in coords.windows(2) {
                        cum.push(*cum.last().unwrap() + graph::haversine(w[0], w[1]));
                    }
                    for w in known.windows(2) {
                        let (a, b) = (w[0], w[1]);
                        if b > a + 1 {
                            let (za, zb) = (filled[a], filled[b]);
                            let span_m = cum[b] - cum[a];
                            for (k, slot) in filled.iter_mut().enumerate().take(b).skip(a + 1) {
                                let t = if span_m > 0.0 {
                                    ((cum[k] - cum[a]) / span_m) as f32
                                } else {
                                    (k - a) as f32 / (b - a) as f32
                                };
                                *slot = za + (zb - za) * t;
                            }
                        }
                    }
                }
                coords
                    .iter()
                    .zip(filled)
                    .map(|(&p, z)| json!([round5(p[0]), round5(p[1]), z.round() as i64]))
                    .collect()
            } else {
                coords.iter().map(|&p| json!([round5(p[0]), round5(p[1])])).collect()
            };
            json!({
                "type": "LineString",
                "coordinates": out,
            })
        }
        GeometryFormat::Polyline | GeometryFormat::Polyline6 => {
            let prec = if fmt == GeometryFormat::Polyline6 { 6 } else { 5 };
            let encoded = crate::polyline::encode(coords.iter().copied(), prec);
            Value::String(encoded)
        }
    }
}

fn resolve_repair_params(body: &AnnotateBody, walk: Option<&HashMap<String, Params>>) -> Result<Option<Params>, Problem> {
    if !body.repair.enabled {
        return Ok(None);
    }
    let street = body.street();
    let default_profile = if street.params.foot { "chill" } else { "safer" };
    let repair_profile = body.repair.profile.as_deref().unwrap_or(default_profile);
    if matches!(repair_profile, "scofflaw" | "alleycat") {
        return Err(Problem::bad(
            "Repairs can use safer, direct, explore or blank for bikes, or chill, direct, explore or blank for walks.",
        ));
    }
    let resolved = street::resolve_with_preferences(
        street.mode,
        repair_profile,
        street.preferences.clone(),
        street.modifiers,
        street::Endpoint::Annotate,
        walk,
    )?;
    Ok(Some(resolved.params))
}

impl App {
    pub fn annotate(&self, body: &AnnotateBody) -> Result<Value, Problem> {
        self.annotate_controlled(body, &SearchControl::request())
    }

    pub(super) fn annotate_controlled(&self, body: &AnnotateBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        if body.line.len() < 2 {
            return Err(Problem::bad("A line needs at least 2 points."));
        }
        if body.line.len() > MAX_LINE_POINTS {
            return Err(Problem::bad("A line can have up to 10,000 points."));
        }
        let points = body.line.iter().map(|p| point(p)).collect::<Result<Vec<_>, _>>()?;
        let p = body.street().params.clone();
        let repair_params = resolve_repair_params(body, self.walk_params.as_ref())?;
        let length: f64 = points.windows(2).map(|w| graph::haversine(w[0], w[1])).sum();
        if length > MAX_LINE_M {
            return Err(Problem::new(400, "too_far", "A line can be up to 300 km long."));
        }
        if length < 1.0 {
            return Err(Problem::bad("A line needs to be at least a metre long."));
        }
        // The map with most of the line; the one whose own area holds its
        // start, then the first, among equals. Points off it go unmatched.
        let (held, map) = self
            .maps
            .iter()
            .enumerate()
            .map(|(i, m)| (points.iter().filter(|&&q| m.holds(q)).count(), m.owns(points[0]), std::cmp::Reverse(i), m))
            .max_by_key(|&(n, owns, i, _)| (n, owns, i))
            .map(|(n, _, _, m)| (n, m))
            .ok_or_else(off_map)?;
        if held == 0 {
            return Err(off_map());
        }
        let m = map.metric(&p);
        let mut search = Some(
            map.searches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap_or_else(|| Search::new(map.g)),
        );
        let matched = matching::match_line(map.g, &m, &map.snapper, &points, control, search.as_mut());
        if !body.repair.enabled
            && let Some(s) = search.take()
        {
            map.return_search(s);
        }
        let mut matched = match matched {
            Ok(matched) => matched,
            Err(reason) => {
                if let Some(s) = search.take() {
                    map.return_search(s);
                }
                return Err(stopped(reason));
            }
        };
        if let Err(reason) = control.request_result() {
            if let Some(s) = search.take() {
                map.return_search(s);
            }
            return Err(stopped(reason));
        }
        if body.ramp_crossings && map.g.car_roads && p.foot && p.sides {
            // Matching preserves the physical line, but its routes have no
            // sidewalk state. Recover continuous model-chosen sides only for
            // the opt-in ramp explanation; default annotations stay unchanged.
            let mut first = 0;
            for end in 1..=matched.runs.len() {
                if end == matched.runs.len() || !matched.runs[end].joined {
                    ramps::walking_sides(map.g, &m, &mut matched.runs[first..end]);
                    first = end;
                }
            }
        }
        let mut infra = Vec::new();
        let mut crossings = Vec::new();
        // Runs that go on from each other (the line turned back in the middle
        // of a stretch) are told as one trip's legs, as a route with a stop
        // there is.
        let mut groups: Vec<&[Run]> = Vec::new();
        let mut first = 0;
        for i in 1..=matched.runs.len() {
            if i == matched.runs.len() || !matched.runs[i].joined {
                if !matched.runs[first..i].is_empty() {
                    groups.push(&matched.runs[first..i]);
                }
                first = i;
            }
        }
        let mut summary_legs: Vec<SummaryLeg<'_>> = Vec::new();
        let mut crossing_items: Vec<(bool, u8)> = Vec::new();
        let mut total_turns: u32 = 0;
        let need_audit_crossings = body.audit.enabled || body.repair.enabled;
        let mut audit_crossings: Vec<Vec<AuditCrossing>> = if need_audit_crossings { Vec::with_capacity(groups.len()) } else { Vec::new() };
        for group in &groups {
            let legs: Vec<Leg> = group
                .iter()
                .map(|run| Leg {
                    g: map.g,
                    m: m.as_ref(),
                    crossings: &map.crossings,
                    route: &run.route,
                })
                .collect();
            let opts = ShapeOptions {
                ramp_crossings: body.ramp_crossings,
                // Avoid building a throwaway RouteSummary per group; aggregate once below.
                summary: false,
                ..ShapeOptions::default()
            };
            let full = shape_legs_full(&p, &legs, opts, false, &[], false, |_, _, _| {});
            if body.summary || body.repair.enabled {
                if let Some(raw_c) = &full.raw_crossings {
                    crossing_items.extend(raw_c.iter().map(|&(_, light, level)| (light, level)));
                }
                if let Some(turns) = full.turn_count {
                    total_turns += turns;
                }
                for run in *group {
                    summary_legs.push(SummaryLeg {
                        g: map.g,
                        m: m.as_ref(),
                        crossings: &map.crossings,
                        route: &run.route,
                    });
                }
            }
            let shaped = serde_json::to_value(&full.answer).expect("shaped annotate group");
            let (group_infra, group_crossings) = remap_group(group, &shaped, &full.kept, &points);
            if need_audit_crossings {
                let raw_c = full.raw_crossings.as_deref().unwrap_or(&[]);
                audit_crossings.push(audit_crossings_for_group(&group_crossings, raw_c));
            }
            infra.extend(group_infra);
            crossings.extend(group_crossings);
        }
        // A crossing told by the point nearest it can move past a turn's.
        crossings.sort_by_key(|c| c["index"].as_u64());
        let matched_m: f64 = matched.runs.iter().map(|r| r.to_m - r.from_m).sum();
        let unmatched = unmatched_spans(&matched.runs.iter().map(|r| (r.from, r.to)).collect::<Vec<_>>(), points.len());
        let share = if unmatched.is_empty() {
            1.0
        } else {
            // Never rounded up to a whole match.
            ((matched_m / length).clamp(0.0, 1.0) * 1000.0).floor().min(999.0) / 1000.0
        };

        let orig_route_summary = if body.summary || body.repair.enabled {
            let crossing_summary = summary::crossing_summary_from(crossing_items);
            let mut sum = summary::summarize_legs_with_overrides(&summary_legs, 0.0, 0.0, Some(total_turns), Some(crossing_summary));
            remap_summary_highlights(&mut sum, &groups, &points);
            Some(sum)
        } else {
            None
        };

        let mut total_settled = matched.settled;
        let mut hotspots_out: Option<Value> = None;
        let mut repair_fields: Option<(Value, Value, Value)> = None;

        if let Some(rep_p) = &repair_params {
            let resolved_avoid = match body.avoid.resolve_for_route_controlled(map, rep_p, control) {
                Ok(a) => a,
                Err(err) => {
                    if let Some(s) = search.take() {
                        map.return_search(s);
                    }
                    return Err(err);
                }
            };
            let repair_m = resolved_avoid.metric;
            let audit_opts = AuditOptions {
                max_hotspots: if body.audit.enabled {
                    body.audit.max_hotspots
                } else {
                    audit::MAX_REPAIR_CANDIDATES
                },
            };
            let repair_opts = RepairOptions {
                max_fixes: body.repair.max_fixes,
                max_extra_duration: body.repair.max_extra_duration,
                max_fix_extra_duration: body.repair.max_fix_extra_duration,
            };
            let res = audit::audit_and_repair_groups_with_budget(
                map.g,
                m.as_ref(),
                repair_m.as_ref(),
                &map.crossings,
                &groups,
                &points,
                Some(&audit_crossings),
                audit_opts,
                repair_opts,
                search.as_mut().expect("search kept for repair"),
                control,
                matched.settled,
                orig_route_summary.as_ref(),
            );
            if let Some(s) = search.take() {
                map.return_search(s);
            }
            let res = res.map_err(stopped)?;
            total_settled += res.settled;
            if body.audit.enabled {
                hotspots_out = Some(serde_json::to_value(&res.hotspots).expect("annotate hotspots"));
            }
            let fmt = body.repair.geometry;
            let repairs_json: Vec<Value> = res
                .repairs
                .iter()
                .map(|r| {
                    let (geometry, steps) = if body.repair.steps {
                        let leg = Leg {
                            g: map.g,
                            m: repair_m.as_ref(),
                            crossings: &map.crossings,
                            route: &r.bypass_route,
                        };
                        let opts = ShapeOptions {
                            geometry: fmt,
                            steps: true,
                            classes: false,
                            infra: false,
                            crossings: false,
                            summary: false,
                            ..ShapeOptions::default()
                        };
                        let full = shape_legs_full(rep_p, std::slice::from_ref(&leg), opts, false, &[], false, |_, _, _| {});
                        let shaped = serde_json::to_value(&full.answer).expect("repair steps");
                        // Source both geometry and steps from the same shaped output so
                        // `steps[].from..=to` always indexes `geometry` identically.
                        (shaped["geometry"].clone(), Some(shaped["steps"].clone()))
                    } else {
                        (format_geometry(&r.bypass_route.coords, &r.bypass_route.ele, fmt), None)
                    };
                    let mut entry = json!({
                        "hotspotId": r.hotspot_id,
                        "hotspotKind": r.hotspot_kind,
                        "street": r.street,
                        "replaceSpan": r.replace_span,
                        "originalSummary": r.original_summary,
                        "bypassSummary": r.bypass_summary,
                        "delta": r.delta,
                        "geometry": geometry,
                    });
                    if let Some(steps) = steps {
                        entry["steps"] = steps;
                    }
                    entry
                })
                .collect();
            let repair_summary_json = serde_json::to_value(&res.repair_summary).expect("repair summary");
            let repaired_geom_json = format_geometry(&res.repaired_coords, &res.repaired_ele, fmt);
            repair_fields = Some((Value::Array(repairs_json), repair_summary_json, repaired_geom_json));
        } else if body.audit.enabled {
            let audit_opts = AuditOptions {
                max_hotspots: body.audit.max_hotspots,
            };
            let hotspots = audit::audit_groups(map.g, m.as_ref(), &map.crossings, &groups, points.len(), Some(&audit_crossings), audit_opts);
            hotspots_out = Some(serde_json::to_value(&hotspots).expect("annotate hotspots"));
        }

        let mut out = json!({
            "attribution": *sidewinder_core::credit::MAP,
            "matched": share,
            "infra": infra,
            "crossings": crossings,
            "unmatched": unmatched,
            "meta": self.meta(started, Some(total_settled), &[map]),
        });
        if body.summary
            && let Some(route_summary) = orig_route_summary
        {
            out["summary"] = serde_json::to_value(&route_summary).expect("annotate summary");
        }
        if let Some(h) = hotspots_out {
            out["hotspots"] = h;
        }
        if let Some((repairs, repair_summary, repaired_geometry)) = repair_fields {
            out["repairs"] = repairs;
            out["repairSummary"] = repair_summary;
            out["repairedGeometry"] = repaired_geometry;
        }
        Ok(out)
    }
}

/// A group of runs' joined line, as shape_legs joins legs (a shared point
/// once): metres along it to each of its points, and the runs' tables
/// (metres along it, position on the input line) one after the other.
struct Joined {
    cum: Vec<f64>,
    table: Vec<(f64, f64)>,
}

impl Joined {
    fn new(group: &[Run]) -> Joined {
        let (line, starts) = crate::shape::join_coords(group.iter().map(|run| run.route.coords.as_slice()));
        let cum = crate::shape::cumulative_distances(&line);
        let table = group
            .iter()
            .zip(starts)
            .flat_map(|(run, s)| {
                let start = cum[s];
                run.table.iter().map(move |&(d, at)| (start + d, at))
            })
            .collect();
        Joined { cum, table }
    }
}

/// The point sent nearest where a line crosses a street (`coord`, near
/// answer coordinate `k`), when points were sent between the two ends of
/// the answer's segment it's on; None when none were, and the crossing keeps
/// the route answer's index (the nearer end of the segment).
fn crossed_at(joined: &Joined, coords: &[Value], kept: &[usize], index: &[usize], k: usize, coord: [f64; 2]) -> Option<usize> {
    let pt = |i: usize| Some([coords.get(i)?[0].as_f64()?, coords.get(i)?[1].as_f64()?]);
    let mut best: Option<(f64, usize, f64)> = None;
    for j in [k.checked_sub(1), Some(k)].into_iter().flatten() {
        let (Some(a), Some(b)) = (pt(j), pt(j + 1)) else {
            continue;
        };
        let (d, f) = project(a, b, coord);
        if best.is_none_or(|x| d < x.0) {
            best = Some((d, j, f));
        }
    }
    let (_, j, f) = best?;
    if index[j + 1] <= index[j] + 1 {
        return None;
    }
    let d = joined.cum[kept[j]] + f * (joined.cum[kept[j + 1]] - joined.cum[kept[j]]);
    let at = position(&joined.table, d);
    let whole = at.floor();
    Some((if at - whole <= 0.5 { whole } else { whole + 1.0 } as usize).clamp(index[j], index[j + 1]))
}

/// The nearest point of a segment to `p` (degrees): metres away, and how far along.
fn project(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> (f64, f64) {
    let kx = a[1].to_radians().cos() * 111_320.0;
    let (bx, by) = (sidewinder_core::geo::longitude_delta(a[0], b[0]) * kx, (b[1] - a[1]) * 110_540.0);
    let (px, py) = (sidewinder_core::geo::longitude_delta(a[0], p[0]) * kx, (p[1] - a[1]) * 110_540.0);
    let l2 = bx * bx + by * by;
    let f = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
    ((px - f * bx).hypot(py - f * by), f)
}

/// The input point each of a group of runs' answer coordinates is: by where
/// it lies along the runs, onto the matched points either side of it, then
/// the nearer input point; the same point where the input has it (a route's
/// own line, sent back). Never before the previous coordinate's.
fn onto_input(group: &[Run], joined: &Joined, shaped: &Value, kept: &[usize], points: &[[f64; 2]]) -> Vec<usize> {
    let (cum, table) = (&joined.cum, &joined.table);
    let (from, to) = (group[0].from, group[group.len() - 1].to);
    let last = points.len() - 1;
    let (lo, hi) = ((from.floor() as usize).min(last), (to.ceil() as usize).min(last));
    let answer = shaped["geometry"]["coordinates"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out: Vec<usize> = Vec::with_capacity(kept.len());
    for (k, &i) in kept.iter().enumerate() {
        // The runs' ends are where they start and end on the input line.
        let at = match k {
            0 => from,
            k if k + 1 == kept.len() => to,
            _ => position(table, cum[i]),
        };
        let whole = at.floor();
        let estimate = (if at - whole <= 0.5 { whole } else { whole + 1.0 } as usize).clamp(lo, hi);
        let floor = out.last().copied().unwrap_or(lo);
        let q = answer.get(k).map(|c| [c[0].as_f64().unwrap_or(f64::NAN), c[1].as_f64().unwrap_or(f64::NAN)]);
        let same = |j: usize| q.is_some_and(|q| round5(points[j][0]) == q[0] && round5(points[j][1]) == q[1]);
        let window = floor.max(estimate.saturating_sub(3))..=(estimate + 3).min(hi);
        let nearest = |strict: bool| {
            window
                .clone()
                .filter(|&j| same(j) && (!strict || out.last().is_none_or(|&p| j > p)))
                .min_by_key(|&j| (j.abs_diff(estimate), j))
        };
        out.push(nearest(true).or_else(|| nearest(false)).unwrap_or(estimate.max(floor)));
    }
    out
}

/// Where on the input line a point `d` metres along a run's route lies,
/// from the matched points either side of it.
fn position(table: &[(f64, f64)], d: f64) -> f64 {
    let c = table.partition_point(|e| e.0 < d);
    if c == 0 {
        return table[0].1;
    }
    if c == table.len() {
        return table[c - 1].1;
    }
    let (a, b) = (table[c - 1], table[c]);
    a.1 + (b.1 - a.1) * (d - a.0) / (b.0 - a.0)
}

/// Remaps `summary.character.highlights[].from/to` from raw joined matched-route
/// coordinate indices onto caller input `points` indices (`0..points.len()`),
/// mirroring `summarize_character`'s exact leg-join coordinate numbering.
fn remap_summary_highlights(summary: &mut sidewinder_core::summary::RouteSummary, groups: &[&[Run]], points: &[[f64; 2]]) {
    let Some(ch) = summary.character.as_mut() else {
        return;
    };
    if ch.highlights.is_empty() || points.is_empty() {
        return;
    }
    let last_pt = points.len() - 1;
    let mut raw_pos: Vec<f64> = Vec::new();
    let mut last_coord: Option<[f64; 2]> = None;
    for group in groups {
        for run in *group {
            let coords = &run.route.coords;
            let same_point = last_coord.zip(coords.first()).is_some_and(|(a, &b)| a == b);
            let skip = usize::from(same_point);
            let cum = crate::shape::cumulative_distances(coords);
            for (k, &d) in cum.iter().enumerate().skip(skip) {
                let at = if k == 0 {
                    run.from
                } else if k + 1 == coords.len() {
                    run.to
                } else if run.table.is_empty() {
                    run.from
                } else {
                    position(&run.table, d)
                };
                raw_pos.push(at.clamp(0.0, last_pt as f64));
            }
            if let Some(&c) = coords.last() {
                last_coord = Some(c);
            }
        }
    }
    if raw_pos.is_empty() {
        return;
    }
    let last_raw = raw_pos.len() - 1;
    for h in &mut ch.highlights {
        let raw_from = h.from.min(last_raw);
        let raw_to = h.to.min(last_raw);
        let from_f = raw_pos[raw_from];
        let to_f = raw_pos[raw_to];
        let from = ((from_f + 1e-6).floor().max(0.0) as usize).min(last_pt);
        let to = if raw_to > raw_from {
            ((to_f - 1e-6).ceil().max(0.0) as usize).clamp(from, last_pt)
        } else {
            from
        };
        h.from = from;
        h.to = to;
    }
}

/// Remaps a shaped group's `infra` and `crossings` indices onto `points`.
pub fn remap_group(group: &[Run], shaped: &Value, kept: &[usize], points: &[[f64; 2]]) -> (Vec<Value>, Vec<Value>) {
    let joined = Joined::new(group);
    let index = onto_input(group, &joined, shaped, kept, points);
    let mut infra = Vec::new();
    for item in shaped["infra"].as_array().into_iter().flatten() {
        let (a, b) = (item[0].as_u64().unwrap_or(0) as usize, item[1].as_u64().unwrap_or(0) as usize);
        infra.push(json!([index[a], index[b], item[2], item[3]]));
    }
    let coords = shaped["geometry"]["coordinates"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut crossings = Vec::new();
    for c in shaped["crossings"].as_array().into_iter().flatten() {
        let mut c = c.clone();
        let k = c["index"].as_u64().unwrap_or(0) as usize;
        let at = match (c["kind"].as_str(), c["coord"][0].as_f64(), c["coord"][1].as_f64()) {
            (Some("cross"), Some(x), Some(y)) => crossed_at(&joined, coords, kept, &index, k, [x, y]),
            _ => None,
        };
        c["index"] = json!(at.unwrap_or(index[k]));
        crossings.push(c);
    }
    (infra, crossings)
}

/// The spans of input points between and around the runs (each run's
/// positions on the line, from and to, in order): [from, to] each, in order,
/// never overlapping. Short runs between two far-apart points would each
/// give the same span: one is enough. Two spans can share an end point.
pub fn unmatched_spans(runs: &[(f64, f64)], n: usize) -> Vec<[usize; 2]> {
    let last = n - 1;
    let mut out: Vec<[usize; 2]> = Vec::new();
    let mut push = |a: usize, b: usize| match out.last_mut() {
        Some(prev) if a < prev[1] => prev[1] = prev[1].max(b),
        _ => out.push([a, b]),
    };
    let mut at = 0.0f64;
    for &(from, to) in runs {
        if from > at + 1e-9 {
            push((at.floor() as usize).min(last), (from.ceil() as usize).min(last));
        }
        at = to;
    }
    if (last as f64) > at + 1e-9 {
        push((at.floor() as usize).min(last), last);
    }
    out
}

pub(super) async fn handler(
    State(app): State<Arc<App>>,
    axum::Extension(grant): axum::Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body: AnnotateBody = match crate::read_gated(&app, &grant, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    let what = street::log_line("annotate", &street, body.line.len());
    run(app, what, move |app, control| {
        app.annotate_controlled(&body, control).map(|out| street::with_profile(app, out, &street))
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

    fn body(value: Value) -> AnnotateBody {
        crate::street::read(value).unwrap()
    }

    /// Routes across the fixture, a grid's corners to each other, by bike and on foot.
    fn routes(app: &App) -> Vec<(&'static str, Value)> {
        let bbox = app.maps[0].coverage.to_json()["bbox"].clone();
        let b: [f64; 4] = serde_json::from_value(bbox).unwrap();
        let (dx, dy) = ((b[2] - b[0]) / 4.0, (b[3] - b[1]) / 4.0);
        let grid: Vec<[f64; 2]> = (1..4)
            .flat_map(|i| (1..4).map(move |j| [b[0] + dx * f64::from(i), b[1] + dy * f64::from(j)]))
            .collect();
        let mut out = Vec::new();
        for mode in ["bike", "walk"] {
            for (i, &a) in grid.iter().enumerate() {
                for &z in &grid[i + 1..] {
                    let request = json!({"waypoints": [a, z], "mode": mode});
                    if let Ok(r) = app.route(&crate::street::read(request).unwrap()) {
                        out.push((mode, r));
                    }
                }
            }
        }
        out
    }

    /// Spans a route answer says nothing with: from and to the same point (a
    /// route snapped exactly at a junction rides its first stretch for 0 m).
    fn spans_with_length(v: &Value, coords: &[Value]) -> Vec<Value> {
        v["infra"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| coords[s[0].as_u64().unwrap() as usize] != coords[s[1].as_u64().unwrap() as usize])
            .cloned()
            .collect()
    }

    #[test]
    fn a_routes_own_line_gets_its_crossings_and_infra_back() {
        let app = app();
        let routes = routes(&app);
        assert!(routes.len() >= 40, "{} routes", routes.len());
        let (mut crossings, mut spans) = (0, 0);
        for (mode, r) in &routes {
            let out = app.annotate(&body(json!({"line": r["geometry"]["coordinates"], "mode": mode}))).unwrap();
            assert_eq!(out["matched"], json!(1.0), "{out}");
            assert_eq!(out["unmatched"], json!([]));
            assert_eq!(out["crossings"], r["crossings"], "{mode}: {}", r["geometry"]["coordinates"]);
            let coords = r["geometry"]["coordinates"].as_array().unwrap();
            assert_eq!(
                spans_with_length(&out, coords),
                spans_with_length(r, coords),
                "{mode}: {}",
                r["geometry"]["coordinates"]
            );
            assert_eq!(out["meta"]["engine"], "sidewinder");
            crossings += r["crossings"].as_array().unwrap().len();
            spans += r["infra"].as_array().unwrap().len();
        }
        assert!(
            crossings >= 10 && spans >= 10,
            "{crossings} crossings, {spans} spans: the routes must say something"
        );
    }

    #[test]
    fn indices_count_the_points_sent() {
        let app = app();
        let (_, r) = routes(&app)
            .into_iter()
            .find(|(p, r)| *p == "bike" && !r["crossings"].as_array().unwrap().is_empty() && !r["infra"].as_array().unwrap().is_empty())
            .expect("a route with crossings and infrastructure");
        // Every point, then a point halfway to the next: point i is sent as 2i.
        let coords: Vec<[f64; 2]> = serde_json::from_value::<Vec<Vec<f64>>>(r["geometry"]["coordinates"].clone())
            .unwrap()
            .iter()
            .map(|p| [p[0], p[1]])
            .collect();
        let mut doubled = Vec::new();
        for w in coords.windows(2) {
            doubled.push(w[0]);
            doubled.push([(w[0][0] + w[1][0]) / 2.0, (w[0][1] + w[1][1]) / 2.0]);
        }
        doubled.push(*coords.last().unwrap());
        let out = app.annotate(&body(json!({"line": doubled}))).unwrap();
        let index = |v: &Value| v.as_u64().unwrap() as usize;
        let (want, got) = (r["crossings"].as_array().unwrap(), out["crossings"].as_array().unwrap());
        assert_eq!(got.len(), want.len(), "{out}");
        for (w, c) in want.iter().zip(got) {
            assert_eq!((&c["coord"], &c["street"], &c["kind"]), (&w["coord"], &w["street"], &w["kind"]));
            // A turn is told at its junction, point 2i; a street crossed
            // between two points, by the nearest point sent, one of 2i - 1
            // to 2i + 1, and never further than the route answer's.
            let (i, k) = (2 * index(&w["index"]), index(&c["index"]));
            let q: [f64; 2] = serde_json::from_value(c["coord"].clone()).unwrap();
            if c["kind"] == "cross" {
                assert!(k.abs_diff(i) <= 1, "{k} for {i}: {c}");
                assert!(graph::haversine(doubled[k], q) <= graph::haversine(doubled[i], q) + 1e-6, "{c}");
            } else {
                assert_eq!(k, i, "{c}");
            }
        }
        let want: Vec<Value> = r["infra"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| json!([2 * index(&s[0]), 2 * index(&s[1]), s[2], s[3]]))
            .collect();
        assert_eq!(out["infra"].as_array().unwrap(), &want);
    }

    #[test]
    fn a_street_crossed_on_a_dense_line_is_told_by_a_point_beside_it() {
        let app = app();
        let mut checked = 0;
        for (mode, r) in routes(&app) {
            if !r["crossings"].as_array().unwrap().iter().any(|c| c["kind"] == "cross") {
                continue;
            }
            // A point every metre or so, as a GPX track of the route might have.
            let coords: Vec<[f64; 2]> = serde_json::from_value::<Vec<Vec<f64>>>(r["geometry"]["coordinates"].clone())
                .unwrap()
                .iter()
                .map(|p| [p[0], p[1]])
                .collect();
            let mut dense = vec![coords[0]];
            for w in coords.windows(2) {
                let n = graph::haversine(w[0], w[1]).ceil().max(1.0) as usize;
                dense.extend((1..=n).map(|k| sidewinder_core::geo::interpolate(w[0], w[1], k as f64 / n as f64)));
            }
            let out = app.annotate(&body(json!({"line": dense, "mode": mode}))).unwrap();
            for c in out["crossings"].as_array().unwrap().iter().filter(|c| c["kind"] == "cross") {
                let q: [f64; 2] = serde_json::from_value(c["coord"].clone()).unwrap();
                let d = graph::haversine(dense[c["index"].as_u64().unwrap() as usize], q);
                assert!(d < 3.0, "{d:.1} m from {c}");
                checked += 1;
            }
        }
        assert!(checked >= 5, "{checked} crossings");
    }

    #[test]
    fn unmatched_spans_never_repeat_or_overlap() {
        // Short runs inside one segment of a sparse line give one span, not three.
        assert_eq!(unmatched_spans(&[(0.0, 5.0), (5.2, 5.4), (5.6, 5.8), (6.0, 9.0)], 10), [[5, 6]]);
        // Overlapping spans merge; spans that only share a point don't.
        assert_eq!(unmatched_spans(&[(0.0, 3.5), (4.0, 4.6), (5.0, 9.0)], 10), [[3, 4], [4, 5]]);
        assert_eq!(unmatched_spans(&[(0.0, 3.5), (3.7, 3.9), (4.5, 9.0)], 10), [[3, 5]]);
        assert_eq!(unmatched_spans(&[(1.5, 3.0), (7.0, 8.5)], 10), [[0, 2], [3, 7], [8, 9]]);
        assert_eq!(unmatched_spans(&[(0.0, 9.0)], 10), Vec::<[usize; 2]>::new());
        assert_eq!(unmatched_spans(&[], 10), [[0, 9]]);
    }

    #[test]
    fn a_stretch_off_the_streets_is_unmatched_not_forced() {
        let app = app();
        let (_, r) = routes(&app)
            .into_iter()
            .filter(|(p, _)| *p == "bike")
            .max_by_key(|(_, r)| r["geometry"]["coordinates"].as_array().unwrap().len())
            .unwrap();
        let mut coords: Vec<Vec<f64>> = serde_json::from_value(r["geometry"]["coordinates"].clone()).unwrap();
        let n = coords.len();
        assert!(n >= 30, "{n} points");
        // The middle third goes 5 km north, far from any street on the map.
        let (a, b) = (n / 3, 2 * n / 3);
        for p in &mut coords[a..b] {
            p[1] += 0.045;
        }
        let out = app.annotate(&body(json!({"line": coords}))).unwrap();
        let spans: Vec<[usize; 2]> = serde_json::from_value(out["unmatched"].clone()).unwrap();
        let share = out["matched"].as_f64().unwrap();
        assert!(share > 0.0 && share < 0.5, "{out}");
        assert!(spans.iter().any(|s| s[0] <= a && s[1] >= b - 1), "the moved points are unmatched: {spans:?}");
        for s in &spans {
            assert!(s[0] < s[1] && s[1] < n);
        }
        for w in spans.windows(2) {
            assert!(w[0][1] <= w[1][0], "in order, never overlapping: {spans:?}");
        }
        // Nothing is told about the unmatched stretch.
        let inside = |i: u64| spans.iter().any(|s| (s[0] as u64) < i && i < s[1] as u64);
        for c in out["crossings"].as_array().unwrap() {
            assert!(!inside(c["index"].as_u64().unwrap()), "{c}");
        }
        for s in out["infra"].as_array().unwrap() {
            assert!(!inside(s[0].as_u64().unwrap()) && !inside(s[1].as_u64().unwrap()), "{s}");
        }
    }

    #[test]
    fn validates_lines_settings_and_map() {
        let app = app();
        let line = json!([[-90.259, 38.6076], [-90.25, 38.6076]]);
        for (request, code) in [
            (json!({"line": []}), "bad_request"),
            (json!({"line": [[-90.259, 38.6076]]}), "bad_request"),
            (json!({"line": vec![[-90.259, 38.6076]; 10_001]}), "bad_request"),
            (json!({"line": [[-90.259, 38.6076], [-90.259, 38.6076]]}), "bad_request"),
            (json!({"line": [[-90.259], [-90.25, 38.6076]]}), "bad_request"),
            (json!({"line": [[181, 0], [0, 0]]}), "bad_request"),
            (json!({"line": [[0, 91], [0, 0]]}), "bad_request"),
            (json!({"line": [[-90.259, 38.6076], [-90.259, 41.4], [-90.25, 38.6076]]}), "too_far"),
            (json!({"line": line, "mode": "car"}), "bad_request"),
            (json!({"line": line, "profile": "other"}), "bad_request"),
            (json!({"line": line, "mode": "walk", "profile": "scofflaw"}), "bad_request"),
            (json!({"line": line, "preferences": {"hills": 9}}), "bad_request"),
            (json!({"line": [[0, 0], [0.01, 0]]}), "off_map"),
            (json!({"line": line, "audit": null}), "bad_request"),
            (json!({"line": line, "audit": "yes"}), "bad_request"),
            (json!({"line": line, "audit": {"maxHotspots": 0}}), "bad_request"),
            (json!({"line": line, "audit": {"maxHotspots": 21}}), "bad_request"),
            (json!({"line": line, "audit": {"maxHotspots": null}}), "bad_request"),
            (json!({"line": line, "audit": {"unknown": true}}), "bad_request"),
            (json!({"line": line, "repair": null}), "bad_request"),
            (json!({"line": line, "repair": 1}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixes": 0}}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixes": 6}}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixes": null}}), "bad_request"),
            (json!({"line": line, "repair": {"maxExtraDuration": -1}}), "bad_request"),
            (json!({"line": line, "repair": {"maxExtraDuration": 1801}}), "bad_request"),
            (json!({"line": line, "repair": {"maxExtraDuration": null}}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixExtraDuration": -1}}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixExtraDuration": 601}}), "bad_request"),
            (json!({"line": line, "repair": {"maxFixExtraDuration": null}}), "bad_request"),
            (json!({"line": line, "repair": {"profile": "car"}}), "bad_request"),
            (json!({"line": line, "repair": {"profile": "bogus"}}), "bad_request"),
            (json!({"line": line, "repair": {"profile": null}}), "bad_request"),
            (json!({"line": line, "repair": {"geometry": "wkt"}}), "bad_request"),
            (json!({"line": line, "repair": {"geometry": null}}), "bad_request"),
            (json!({"line": line, "repair": {"steps": null}}), "bad_request"),
            (json!({"line": line, "repair": {"extra": true}}), "bad_request"),
            (json!({"line": line, "bogus": true}), "bad_request"),
        ] {
            assert_eq!(
                crate::street::read::<AnnotateBody>(request.clone())
                    .and_then(|b| app.annotate(&b))
                    .unwrap_err()
                    .code,
                code,
                "{request}"
            );
        }
        let mut invalid = body(json!({"line": line}));
        invalid.line[0][0] = f64::NAN;
        assert_eq!(app.annotate(&invalid).unwrap_err().code, "bad_request");
        invalid.line[0][0] = f64::INFINITY;
        assert_eq!(app.annotate(&invalid).unwrap_err().code, "bad_request");
        // 10,000 points are fine, repeats and all (a route's own, each sent
        // over and over); a third number, the elevation, is ignored.
        let (_, r) = routes(&app).into_iter().next().unwrap();
        let coords = r["geometry"]["coordinates"].as_array().unwrap();
        let each = 10_000 / coords.len();
        let mut many: Vec<Value> = coords.iter().flat_map(|p| std::iter::repeat_n(p.clone(), each)).collect();
        many.resize(10_000, coords.last().unwrap().clone());
        let out = app.annotate(&body(json!({"line": many}))).unwrap();
        assert_eq!(out["matched"], json!(1.0), "{out}");
        assert_eq!(out["crossings"].as_array().unwrap().len(), r["crossings"].as_array().unwrap().len());
    }

    #[test]
    fn default_annotate_omits_audit_and_repair_and_opt_in_audits_and_repairs_fixture() {
        let app = app();
        // Plan direct bike routes across Tower Grove; at least one should hit
        // busy arterials or unsignalized crossings where safer has a bypass.
        let bbox = app.maps[0].coverage.to_json()["bbox"].clone();
        let b: [f64; 4] = serde_json::from_value(bbox).unwrap();
        let (dx, dy) = ((b[2] - b[0]) / 4.0, (b[3] - b[1]) / 4.0);
        let grid: Vec<[f64; 2]> = (1..4)
            .flat_map(|i| (1..4).map(move |j| [b[0] + dx * f64::from(i), b[1] + dy * f64::from(j)]))
            .collect();

        let mut saw_default_clean = false;
        let mut saw_hotspots = 0usize;
        let mut saw_repaired = 0usize;
        for (i, &a) in grid.iter().enumerate() {
            for &z in &grid[i + 1..] {
                let Ok(r) = app.route(&crate::street::read(json!({"waypoints": [a, z], "mode": "bike", "profile": "direct"})).unwrap()) else {
                    continue;
                };
                let coords = &r["geometry"]["coordinates"];
                if !saw_default_clean {
                    let base = app.annotate(&body(json!({"line": coords, "mode": "bike", "profile": "direct"}))).unwrap();
                    assert!(base.get("hotspots").is_none());
                    assert!(base.get("repairs").is_none());
                    assert!(base.get("repairSummary").is_none());
                    assert!(base.get("repairedGeometry").is_none());
                    assert!(base.get("summary").is_some());
                    saw_default_clean = true;
                }
                let out = app
                    .annotate(&body(json!({
                        "line": coords,
                        "mode": "bike",
                        "profile": "direct",
                        "audit": {"maxHotspots": 10},
                        "repair": {"maxFixes": 3, "geometry": "geojson", "steps": true}
                    })))
                    .unwrap();
                let hotspots = out["hotspots"].as_array().expect("hotspots");
                if !hotspots.is_empty() {
                    saw_hotspots += 1;
                    // Strictly non-increasing severity score ordering.
                    for w in hotspots.windows(2) {
                        assert!(w[0]["score"].as_f64().unwrap() >= w[1]["score"].as_f64().unwrap());
                    }
                    // Every hotspot span fits within the input line.
                    let n = coords.as_array().unwrap().len();
                    for h in hotspots {
                        let lo = h["inputSpan"][0].as_u64().unwrap() as usize;
                        let hi = h["inputSpan"][1].as_u64().unwrap() as usize;
                        assert!(lo <= hi && hi < n, "{h} vs n={n}");
                    }
                }
                let repairs = out["repairs"].as_array().expect("repairs");
                assert_eq!(out["repairSummary"]["fixCount"].as_u64().unwrap() as usize, repairs.len());
                assert!(out["repairedGeometry"]["coordinates"].is_array());
                if !repairs.is_empty() {
                    saw_repaired += 1;
                    assert!(out["repairSummary"]["totalExtraDuration"].as_f64().unwrap() <= 420.0 + 0.1);
                    let mut prev_end: Option<usize> = None;
                    for rep in repairs {
                        let [s, e]: [usize; 2] = serde_json::from_value(rep["replaceSpan"].clone()).unwrap();
                        assert!(s <= e && e < coords.as_array().unwrap().len());
                        if let Some(pe) = prev_end {
                            assert!(s >= pe, "overlapping repairs: {rep} after {pe}");
                        }
                        prev_end = Some(e);
                        assert!(rep["geometry"]["coordinates"].is_array());
                        assert!(rep["steps"].is_array());
                    }
                    // Also check polyline6 format works cleanly on the repaired route.
                    let poly_out = app
                        .annotate(&body(json!({
                            "line": coords,
                            "mode": "bike",
                            "profile": "direct",
                            "repair": {"maxFixes": 3, "geometry": "polyline6"}
                        })))
                        .unwrap();
                    assert!(poly_out["repairedGeometry"].is_string());
                    assert!(poly_out.get("hotspots").is_none());
                    for rep in poly_out["repairs"].as_array().unwrap() {
                        assert!(rep["geometry"].is_string());
                        assert!(rep.get("steps").is_none());
                    }
                }
            }
        }
        assert!(saw_default_clean);
        assert!(saw_hotspots >= 5, "expected hotspots on Tower Grove direct routes, got {saw_hotspots}");
        assert!(saw_repaired >= 1, "expected at least one bypass repair on Tower Grove direct routes");
    }

    #[tokio::test]
    async fn auth_json_method_and_body_limits_match_route() {
        let base = app();
        let app = Arc::new(App::new(base.maps[0].g).with_keys(vec!["test".into()]));
        let line = json!({"line": [[-90.259, 38.6076], [-90.25, 38.6076]]}).to_string();
        for (method, auth, payload, status, code) in [
            ("POST", false, line.clone(), 401, Some("unauthorized")),
            ("GET", true, String::new(), 405, Some("method_not_allowed")),
            ("POST", true, "{".into(), 400, Some("bad_request")),
            ("POST", true, " ".repeat((1 << 20) + 1), 413, Some("too_large")),
            ("POST", true, line, 200, None),
        ] {
            let mut req = Request::builder().method(method).uri("/v1/annotate").header("content-type", "application/json");
            if auth {
                req = req.header("authorization", "Bearer test");
            }
            let r = router(app.clone()).oneshot(req.body(Body::from(payload)).unwrap()).await.unwrap();
            assert_eq!(r.status().as_u16(), status);
            let bytes = to_bytes(r.into_body(), 1 << 20).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            match code {
                Some(code) => assert_eq!(v["code"], code),
                None => {
                    for key in ["matched", "infra", "crossings", "unmatched", "meta"] {
                        assert!(!v[key].is_null(), "{key}: {v}");
                    }
                }
            }
        }
    }

    #[test]
    fn controlled_endpoint_reports_cancellation_and_work_limit() {
        let app = app();
        let line = body(json!({"line": [[-90.259, 38.6076], [-90.25, 38.6076]]}));
        let control = SearchControl {
            max_settled: 0,
            ..SearchControl::default()
        };
        assert_eq!(app.annotate_controlled(&line, &control).unwrap_err().code, "search_exhausted");
        control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(app.annotate_controlled(&line, &control).unwrap_err().code, "cancelled");
    }

    #[test]
    fn straight_street_unsignalized_crossing_repairs_via_http_and_aligns_steps() {
        // Long collinear east-west quiet street (6 segments of ~150 m each = ~900 m) crossed
        // at its midpoint (node 3) by a 4-lane busy arterial (unlit at node 3, signalized 60 m north).
        use sidewinder_core::kinds;
        use sidewinder_core::test_support::Network;
        let nodes = [
            [0, 0],           // 0
            [15_000, 0],      // 1
            [30_000, 0],      // 2
            [45_000, 0],      // 3 (unlit crossing of Grand Ave!)
            [60_000, 0],      // 4
            [75_000, 0],      // 5
            [90_000, 0],      // 6
            [30_000, 6_000],  // 7 (~66 m north)
            [45_000, 6_000],  // 8 (signalized crossing!)
            [60_000, 6_000],  // 9
            [45_000, -5_000], // 10
            [45_000, 11_000], // 11
        ];
        let mut net = Network::new(&nodes);
        for (a, b, name) in [
            (0, 1, 1),
            (1, 2, 1),
            (2, 3, 1),
            (3, 4, 1),
            (4, 5, 1),
            (5, 6, 1),
            (2, 7, 3),
            (7, 8, 4),
            (8, 9, 4),
            (9, 4, 3),
        ] {
            let e = net.edge(a, b);
            e.way.name = name;
            e.way.level = kinds::QUIET;
            e.way.surface = 5;
        }
        for (a, b) in [(10, 3), (3, 8), (8, 11)] {
            let e = net.edge(a, b);
            e.way.name = 2;
            e.way.road_class = kinds::RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.lanes = 4;
            e.way.maxspeed_fwd = 60.0;
            e.way.maxspeed_bwd = 60.0;
            e.way.surface = 5;
        }
        net.flags[8] = kinds::N_SIGNALS;
        let mut g = net.build();
        let strings = ["", "Maple St", "Grand Ave", "Side St", "Oak St", "asphalt"];
        let mut offsets = vec![0u32];
        let mut bytes = Vec::new();
        for s in strings {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
        let syn_app = Arc::new(App::new(Box::leak(Box::new(g))));
        let sg = syn_app.maps[0].g;
        let line: Vec<[f64; 2]> = (0..=6).map(|i| sg.coord(i)).collect();

        // GeoJSON + steps alignment.
        let out = syn_app
            .annotate(&body(json!({
                "line": line,
                "mode": "bike",
                "profile": "direct",
                "audit": true,
                "repair": {"steps": true, "geometry": "geojson"}
            })))
            .unwrap();
        let repairs = out["repairs"].as_array().unwrap();
        assert_eq!(repairs.len(), 1, "straight-street crossing must repair: {out}");
        let r0 = &repairs[0];
        let coords = r0["geometry"]["coordinates"].as_array().unwrap();
        for step in r0["steps"].as_array().unwrap() {
            let from = step["from"].as_u64().unwrap() as usize;
            let to = step["to"].as_u64().unwrap() as usize;
            assert!(
                from <= to && to < coords.len(),
                "step indices out of range for geojson: {step} vs {}",
                coords.len()
            );
        }
        assert!(r0["delta"]["unsignalizedBusyCrossings"].as_i64().unwrap() <= -1);

        // Polyline6 + steps alignment.
        let poly_out = syn_app
            .annotate(&body(json!({
                "line": line,
                "mode": "bike",
                "profile": "direct",
                "repair": {"steps": true, "geometry": "polyline6"}
            })))
            .unwrap();
        let p0 = &poly_out["repairs"][0];
        let decoded = crate::polyline::decode(p0["geometry"].as_str().unwrap(), 6);
        for step in p0["steps"].as_array().unwrap() {
            let from = step["from"].as_u64().unwrap() as usize;
            let to = step["to"].as_u64().unwrap() as usize;
            assert!(
                from <= to && to < decoded.len(),
                "step indices out of range for polyline6: {step} vs {}",
                decoded.len()
            );
        }

        // Hard avoid polygon covering Oak St bypass blocks the repair cleanly.
        let oak_box = [
            [sg.coord(8)[0] - 0.0005, sg.coord(8)[1] - 0.0005],
            [sg.coord(8)[0] + 0.0005, sg.coord(8)[1] - 0.0005],
            [sg.coord(8)[0] + 0.0005, sg.coord(8)[1] + 0.0005],
            [sg.coord(8)[0] - 0.0005, sg.coord(8)[1] + 0.0005],
            [sg.coord(8)[0] - 0.0005, sg.coord(8)[1] - 0.0005],
        ];
        let avoid_out = syn_app
            .annotate(&body(json!({
                "line": line,
                "mode": "bike",
                "profile": "direct",
                "avoid": [{"id": "oak-closed", "polygon": oak_box, "hard": true}],
                "repair": true
            })))
            .unwrap();
        assert!(
            avoid_out["repairs"].as_array().unwrap().is_empty(),
            "hard avoid polygon must block bypass: {avoid_out}"
        );
    }

    #[test]
    fn repair_profile_refuses_scofflaw_and_inherits_modifiers_and_walk_tuning() {
        let line = json!([[-90.259, 38.6076], [-90.25, 38.6076]]);
        let bad = body(json!({"line": line, "mode": "bike", "repair": {"profile": "scofflaw"}}));
        assert_eq!(app().annotate(&bad).unwrap_err().code, "bad_request");

        // direct + newRider: true preserves newRider into repair_params.
        let nr = body(json!({
            "line": line,
            "mode": "bike",
            "profile": "direct",
            "modifiers": {"newRider": true},
            "repair": true
        }));
        assert!(nr.street().modifiers.new_rider);
        let rep_p = resolve_repair_params(&nr, None).unwrap().unwrap();
        assert!(rep_p.new_rider, "newRider modifier must survive direct -> safer repair resolution");

        // walk_params tuning applies to walk repair profile resolution.
        let walk_tuned = App::new(app().maps[0].g)
            .with_walk_params(&json!({"walk-local": {"cross_busy": 77.0}}))
            .unwrap();
        let wb = body(json!({"line": line, "mode": "walk", "profile": "direct", "repair": true}));
        let walk_rep = resolve_repair_params(&wb, walk_tuned.walk_params()).unwrap().unwrap();
        assert_eq!(walk_rep.cross_busy, 77.0);
    }

    #[test]
    fn repair_summary_matches_top_level_summary_when_no_fixes() {
        let app = app();
        let (_, r) = routes(&app).into_iter().find(|(m, _)| *m == "bike").unwrap();
        let coords = &r["geometry"]["coordinates"];
        let out = app
            .annotate(&body(json!({
                "line": coords,
                "mode": "bike",
                "profile": "safer",
                "repair": {"maxExtraDuration": 0}
            })))
            .unwrap();
        assert_eq!(out["repairSummary"]["fixCount"], 0);
        assert_eq!(out["repairSummary"]["summary"], out["summary"]);
    }
}
