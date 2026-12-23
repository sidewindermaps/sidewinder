//! `POST /v1/annotate`: the bike infrastructure and busy crossings along a
//! line drawn on streets, told as a route answer tells them (docs/API.md).
//!
//! The line is matched onto one map (`sidewinder_core::matching`); each
//! matched run is shaped by `shape_legs`, the code every route answer goes
//! through, and its answer's indices are moved onto the input line.

use super::*;
use crate::admission::run;
use crate::shape::{ShapeOptions, round5, shape_legs_full};
use axum::extract::State;
use serde::Deserialize;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotateBody {
    #[serde(default, rename = "rampCrossings")]
    pub ramp_crossings: bool,
    /// Include standardized measured summary over the matched route runs (default `true`).
    #[serde(default = "default_true")]
    pub summary: bool,
    /// [lng, lat] each; anything after the first two numbers is ignored.
    pub line: Vec<Vec<f64>>,
    #[serde(skip)]
    pub street: Option<sidewinder_core::preferences::Resolved>,
}

street_request! { AnnotateBody => Annotate }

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
        let mut search = map
            .searches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Search::new(map.g));
        let matched = matching::match_line(map.g, &m, &map.snapper, &points, control, Some(&mut search));
        map.return_search(search);
        control.request_result().map_err(stopped)?;
        let mut matched = matched.map_err(stopped)?;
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
                groups.push(&matched.runs[first..i]);
                first = i;
            }
        }
        let mut summary_legs: Vec<SummaryLeg<'_>> = Vec::new();
        let mut crossing_items: Vec<(bool, u8)> = Vec::new();
        let mut total_turns: u32 = 0;
        for group in groups.into_iter().filter(|g| !g.is_empty()) {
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
            if body.summary {
                if let Some(raw_c) = &full.raw_crossings {
                    crossing_items.extend(raw_c.iter().map(|&(_, light, level)| (light, level)));
                }
                if let Some(turns) = full.turn_count {
                    total_turns += turns;
                }
                for run in group {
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
        let mut out = json!({
            "attribution": *sidewinder_core::credit::MAP,
            "matched": share,
            "infra": infra,
            "crossings": crossings,
            "unmatched": unmatched,
            "meta": self.meta(started, Some(matched.settled), &[map]),
        });
        if body.summary {
            let crossing_summary = summary::crossing_summary_from(crossing_items);
            let route_summary = summary::summarize_legs_with_overrides(&summary_legs, 0.0, 0.0, Some(total_turns), Some(crossing_summary));
            out["summary"] = serde_json::to_value(&route_summary).expect("annotate summary");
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
}
