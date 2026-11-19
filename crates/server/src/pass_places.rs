//! Passing places worth seeing (#136, design notes): a route
//! that goes a little out of its way to pass a few places from the places
//! index, chosen by the engine, and says which.
//!
//! A route request with `passPlaces` is planned as asked first (the plain
//! route: exactly the request without it). Then the places along it come
//! from the places index of the region holding the trip's start, within
//! `corridor` of its line; those that meet the floors are candidates. A
//! candidate within `within` of the line is passed anyway and costs
//! nothing. The best few others (`SHORTLIST`, by worth) are priced one by
//! one with a pass-by search past each (`Map::passing_route`, the route's
//! own search), and the pick is the set of at most `max` places, 180 m
//! apart along the line, within the time budget, with the most worth less
//! `PER_MINUTE` a minute of extra time. The route is planned past every
//! picked place as pass-by points, and checked as the client sees it: its
//! extra time within the budget, by bike no more busy metres (plus
//! `BUSY_SLACK_M`) or unlit busy crossings than the plain route
//! (`busyGuard`), and no spur the plain route hasn't got. A failed check
//! drops one planned place and plans again, at most `REPLANS` times; then
//! the answer is the plain route. Nothing here fails a request that the
//! plain route answers.
//!
//! A place with an outline in the index (a park, a campus) is passed at its
//! edge (`outline_pass`); the same serves a pass-by waypoint's `place`.

use crate::pass_by;
use crate::place_source::AlongAsk;
use crate::shape::shape_legs_kept;
use crate::{App, Leg, Map, Problem};
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::geo::{haversine, longitude_delta, to_deg};
use sidewinder_core::graph::Graph;
use sidewinder_core::outline::{M_PER_DEG_LAT, M_PER_DEG_LNG, Polygons, Prepared};
use sidewinder_core::pass::Pass;
use sidewinder_core::route::Route;
use sidewinder_core::search::{SearchControl, Snap};
use sidewinder_core::snap::Snapper;
use std::sync::Arc;

mod on_loops;
pub(crate) use on_loops::LoopTrip;

/// Worth a minute of extra time costs (DECISIONS, #136).
const PER_MINUTE: f64 = 0.5;
/// Two picked places at least this far apart along the line (a client's `APART_M`).
const APART_M: f64 = 180.0;
/// At most this many places priced a request.
const SHORTLIST: usize = 6;
/// Places along the line asked of the index: its bins spread them.
const ALONG_LIMIT: usize = 40;
/// Places passed anyway that the pick weighs, best first.
const ANYWAY: usize = 12;
/// Re-plans after a failed check, then the plain route.
const REPLANS: usize = 2;
/// Busy metres a route past places may add (a busy street's corner).
const BUSY_SLACK_M: f64 = 25.0;
/// A planned place is searched this much nearer than `within`, so the
/// answer's simplified line still comes within `within` of it.
const PLANNED_MARGIN_M: f64 = 1.0;
/// The budget's ceiling, seconds.
const MAX_BUDGET_S: f64 = 1800.0;

const BUSY_STREETS: &str = "busy_streets";
const UNLIT_CROSSINGS: &str = "unlit_crossings";
const SPUR: &str = "spur";
const WORK: &str = "work";

/// `passPlaces` as sent: every field optional.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PassPlaces {
    #[serde(default)]
    pub interests: Vec<String>,
    pub min_detour_score: Option<f64>,
    pub min_quality: Option<f64>,
    #[serde(default)]
    pub chains: bool,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub only: Option<Vec<String>>,
    pub max: Option<f64>,
    pub max_extra_duration: Option<f64>,
    pub max_extra_share: Option<f64>,
    pub within: Option<f64>,
    pub corridor: Option<f64>,
    pub busy_guard: Option<bool>,
}

/// `passPlaces`, checked, with its defaults.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    interests: Vec<String>,
    min_detour_score: Option<f64>,
    min_quality: Option<f64>,
    chains: bool,
    exclude: Vec<String>,
    only: Option<Vec<String>>,
    max: usize,
    max_extra: f64,
    share: f64,
    within: f64,
    corridor: f64,
    guard: bool,
}

fn ranged(v: Option<f64>, default: f64, range: std::ops::RangeInclusive<f64>, message: &str) -> Result<f64, Problem> {
    match v {
        None => Ok(default),
        Some(x) if x.is_finite() && range.contains(&x) => Ok(x),
        Some(_) => Err(Problem::bad(format!("passPlaces.{message}"))),
    }
}

impl PassPlaces {
    /// Checked for a loop (#209): as for a route, without the fields a
    /// loop has no use for. A loop's places fit inside its length, so it
    /// has no time budget, and it finds its places around its start, not
    /// along a line.
    pub(crate) fn check_loop(&self, foot: bool) -> Result<Ask, Problem> {
        for (field, sent) in [
            ("maxExtraDuration", self.max_extra_duration.is_some()),
            ("maxExtraShare", self.max_extra_share.is_some()),
            ("corridor", self.corridor.is_some()),
        ] {
            if sent {
                return Err(Problem::bad(format!(
                    "passPlaces.{field} is for routes: a loop's places fit inside its length."
                )));
            }
        }
        self.check(foot)
    }

    /// Checked before any search, with the mode's defaults (`foot`).
    pub(crate) fn check(&self, foot: bool) -> Result<Ask, Problem> {
        const INTERESTS: &str = "Couldn't read that request: interests are up to 64 slugs of 1 to 64 characters.";
        if self.interests.len() > 64 || self.interests.iter().any(|s| s.is_empty() || s.chars().count() > 64) {
            return Err(Problem::bad(INTERESTS));
        }
        if self.exclude.iter().any(|s| s.is_empty() || s.chars().count() > 128) {
            return Err(Problem::bad("Couldn't read that request: exclude is a list of ids of 1 to 128 characters."));
        }
        if self.exclude.len() > 500 {
            return Err(Problem::bad("Places can exclude up to 500 ids."));
        }
        if let Some(only) = &self.only {
            if only.is_empty() {
                return Err(Problem::bad("passPlaces.only needs at least one id."));
            }
            if only.iter().any(|s| s.is_empty() || s.chars().count() > 128) {
                return Err(Problem::bad("Couldn't read that request: only is a list of ids of 1 to 128 characters."));
            }
            if only.len() > 100 {
                return Err(Problem::bad("passPlaces can list up to 100 ids in only."));
            }
        }
        let max = match self.max {
            None => 3,
            Some(x) if x.fract() == 0.0 && (1.0..=5.0).contains(&x) => x as usize,
            Some(_) => return Err(Problem::bad("passPlaces.max is a whole number from 1 to 5.")),
        };
        let (min_detour_score, min_quality) = if self.only.is_some() {
            (
                self.min_detour_score
                    .map(|x| ranged(Some(x), 6.0, 3.0..=10.0, "minDetourScore is a number from 3 to 10."))
                    .transpose()?,
                self.min_quality
                    .map(|x| ranged(Some(x), 5.0, 0.0..=10.0, "minQuality is a number from 0 to 10."))
                    .transpose()?,
            )
        } else {
            (
                Some(ranged(self.min_detour_score, 6.0, 3.0..=10.0, "minDetourScore is a number from 3 to 10.")?),
                Some(ranged(self.min_quality, 5.0, 0.0..=10.0, "minQuality is a number from 0 to 10.")?),
            )
        };
        Ok(Ask {
            interests: self.interests.clone(),
            min_detour_score,
            min_quality,
            chains: self.chains,
            exclude: self.exclude.clone(),
            only: self.only.clone(),
            max,
            max_extra: ranged(
                self.max_extra_duration,
                300.0,
                0.0..=MAX_BUDGET_S,
                "maxExtraDuration is a number of seconds from 0 to 1800.",
            )?,
            share: ranged(self.max_extra_share, 0.15, 0.0..=1.0, "maxExtraShare is a number from 0 to 1.")?,
            within: ranged(
                self.within,
                pass_by::DEFAULT_WITHIN_M,
                10.0..=200.0,
                "within is a number of metres from 10 to 200.",
            )?,
            corridor: ranged(
                self.corridor,
                if foot { 200.0 } else { 400.0 },
                50.0..=1000.0,
                "corridor is a number of metres from 50 to 1000.",
            )?,
            guard: self.busy_guard.unwrap_or(!foot),
        })
    }
}

/// Refused before any search: a drive, or a request with pass-by waypoints.
pub(crate) fn refuse(car: bool, pass_bys: &[pass_by::PassBy]) -> Result<(), Problem> {
    if car {
        return Err(Problem::bad("Passing places is for trips by bike and on foot."));
    }
    if !pass_bys.is_empty() {
        return Err(Problem::bad("passPlaces picks its own pass-by points: send it without pass-by waypoints."));
    }
    Ok(())
}

impl Ask {
    pub(crate) fn within(&self) -> f64 {
        self.within
    }

    /// Whether a place with `score` and `quality` passes the request's floors.
    /// When `only` is given, the default floors don't apply; any explicitly
    /// sent floor still does.
    fn qualifies(&self, score: Option<f64>, quality: Option<f64>) -> bool {
        match (self.min_detour_score, self.min_quality) {
            (None, None) => true,
            (Some(ds), None) => score.is_some_and(|s| s >= ds),
            (None, Some(mq)) => quality.is_some_and(|q| q >= mq),
            (Some(ds), Some(mq)) => {
                let sight = score.is_some_and(|s| s >= ds);
                if self.interests.is_empty() {
                    sight
                } else {
                    sight || quality.is_some_and(|q| q >= mq)
                }
            }
        }
    }

    /// Worth of a qualifying place; an unscored place chosen explicitly in
    /// `only` still gets a positive worth so it can be picked and passed.
    fn worth(&self, score: Option<f64>, quality: Option<f64>) -> f64 {
        score.or(quality).unwrap_or(if self.only.is_some() { 5.0 } else { 0.0 })
    }

    /// The budget for a plain route of `time` seconds.
    fn budget(&self, time: f64) -> f64 {
        self.max_extra.max(self.share * time).min(MAX_BUDGET_S)
    }
}

// ---------------------------------------------------------------- shapes

/// A place's outline from the places index, for passing it at its edge.
pub(crate) struct Outline {
    /// The place's point.
    pub point: [f64; 2],
    pub polygons: Polygons,
    /// The outline's bounding circle: its box's centre, and the farthest vertex from it.
    pub center: [f64; 2],
    pub radius: f64,
}

impl Outline {
    /// None for an empty outline.
    pub(crate) fn new(point: [f64; 2], polygons: Polygons) -> Option<Outline> {
        let pts: Vec<[f64; 2]> = polygons.iter().flatten().flatten().copied().collect();
        if pts.len() < 3 {
            return None;
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for p in &pts {
            lo = [lo[0].min(p[0]), lo[1].min(p[1])];
            hi = [hi[0].max(p[0]), hi[1].max(p[1])];
        }
        let center = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
        let radius = pts.iter().map(|&p| haversine(center, p)).fold(0.0, f64::max);
        Some(Outline {
            point,
            polygons,
            center,
            radius,
        })
    }
}

/// Distances to a point, or to an outline's edge (0 inside it), on a flat
/// measure about it, as `/v1/places/along` measures (`outline::Prepared`).
pub(crate) struct Fitter {
    origin: [f64; 2],
    k: f64,
    point: [f64; 2],
    prepared: Prepared,
}

impl Fitter {
    pub(crate) fn new(point: [f64; 2], outline: Option<&Outline>) -> Fitter {
        let origin = outline.map_or(point, |o| o.center);
        let k = origin[1].to_radians().cos();
        let mut f = Fitter {
            origin,
            k,
            point: [0.0; 2],
            prepared: Prepared::new(Vec::new()),
        };
        f.point = f.xy(point);
        if let Some(o) = outline {
            let projected = o
                .polygons
                .iter()
                .map(|poly| poly.iter().map(|ring| ring.iter().map(|&q| f.xy(q)).collect()).collect())
                .collect();
            f.prepared = Prepared::new(projected);
        }
        f
    }

    fn xy(&self, q: [f64; 2]) -> [f64; 2] {
        [
            longitude_delta(self.origin[0], q[0]) * self.k * M_PER_DEG_LNG,
            (q[1] - self.origin[1]) * M_PER_DEG_LAT,
        ]
    }

    /// Metres from `q` to the point, or to the outline's edge (0 inside it).
    pub(crate) fn to(&self, q: [f64; 2]) -> f64 {
        self.fit(q, q, f64::INFINITY).1
    }

    /// Metres from `q` to the point, or to the outline's edge (never 0 merely
    /// for being inside), looking at nothing farther than `cap`.
    pub(crate) fn to_edge(&self, q: [f64; 2], cap: f64) -> f64 {
        self.prepared.to_edge(self.xy(q), self.point, cap)
    }

    /// Along the segment `a`-`b`, how far (0 to 1), metres off, and the
    /// side (positive: left), looking at nothing farther than `cap`.
    fn fit(&self, a: [f64; 2], b: [f64; 2], cap: f64) -> (f64, f64, f64) {
        self.prepared.fit(self.xy(a), self.xy(b), self.point, cap)
    }

    /// The nearest point of `line[range]`: (metres, its segment's first point, how far along it).
    pub(crate) fn closest(&self, line: &[[f64; 2]], range: std::ops::RangeInclusive<usize>) -> (f64, usize, f64) {
        let (start, end) = (*range.start(), *range.end());
        if start == end {
            return (self.fit(line[start], line[start], f64::INFINITY).1, start, 0.0);
        }
        let mut best = (f64::INFINITY, start, 0.0);
        for i in start..end {
            let (t, off, _) = self.fit(line[i], line[i + 1], best.0);
            if off < best.0 {
                best = (off, i, t);
            }
        }
        best
    }

    /// Over the whole line (`cum`: metres along at each point): metres
    /// along at the closest approach, metres off, and whether it's on the left.
    fn on_line(&self, line: &[[f64; 2]], cum: &[f64]) -> (f64, f64, bool) {
        let mut best: (f64, f64, f64) = (0.0, f64::INFINITY, 0.0);
        for i in 0..line.len().saturating_sub(1) {
            let (t, off, cross) = self.fit(line[i], line[i + 1], best.1);
            if off < best.1 {
                best = (cum[i] + t * (cum[i + 1] - cum[i]), off, cross);
            }
        }
        if line.len() == 1 {
            best = (0.0, self.fit(line[0], line[0], f64::INFINITY).1, 0.0);
        }
        (best.0, best.1, best.2 > 0.0)
    }
}

/// Metres along a line at each of its points.
fn cumulative(line: &[[f64; 2]]) -> Vec<f64> {
    let mut out = Vec::with_capacity(line.len());
    out.push(0.0);
    for w in line.windows(2) {
        out.push(out[out.len() - 1] + haversine(w[0], w[1]));
    }
    out
}

/// Samples on a stretch's segment near an outline, metres apart at most.
const SAMPLE_M: f64 = 2.0;

/// An outline as a pass-by point: the stretches whose line comes within
/// `within` of its edge or runs inside it, with the shares of each that do
/// (sampled every `SAMPLE_M`), from the snapping index's stretches within
/// its bounding circle plus `within`. The search's estimate takes that
/// circle as the point's reach, so its lower bound holds.
pub(crate) fn outline_pass(snapper: &Snapper, g: &Graph, m: &Metric, o: &Outline, within: f64) -> Pass {
    let reach = o.radius + within;
    let fitter = Fitter::new(o.point, Some(o));
    let mut stretches = Vec::new();
    for (e, _) in snapper.passing(g, m, o.center, reach) {
        let pts: Vec<[f64; 2]> = g.edge_points(e as usize).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
        let lens: Vec<f64> = pts.windows(2).map(|w| haversine(w[0], w[1])).collect();
        let total = lens.iter().sum::<f64>().max(1e-9);
        let mut spans: Vec<(f64, f64)> = Vec::new();
        let mut before = 0.0;
        let mut open = false;
        for (w, &len) in pts.windows(2).zip(&lens) {
            if fitter.fit(w[0], w[1], within).1 > within {
                open = false;
                before += len;
                continue;
            }
            let n = (len / SAMPLE_M).ceil().max(1.0) as usize;
            for j in 0..=n {
                let t = j as f64 / n as f64;
                let q = [w[0][0] + (w[1][0] - w[0][0]) * t, w[0][1] + (w[1][1] - w[0][1]) * t];
                if fitter.fit(q, q, within).1 <= within {
                    let frac = ((before + len * t) / total).clamp(0.0, 1.0);
                    match spans.last_mut() {
                        Some(last) if open => last.1 = frac,
                        _ => spans.push((frac, frac)),
                    }
                    open = true;
                } else {
                    open = false;
                }
            }
            before += len;
        }
        if !spans.is_empty() {
            stretches.push((e, spans));
        }
    }
    Pass::from_stretches(o.center, reach, stretches)
}

// ---------------------------------------------------------------- measures

/// What the checks read from an answer as the client sees it.
struct Measures {
    line: Vec<[f64; 2]>,
    cum: Vec<f64>,
    busy_m: f64,
    /// Busy stretches: metres along at their middle, and their points.
    busy: Vec<(f64, Vec<[f64; 2]>)>,
    /// Unlit busy crossings: metres along, and where.
    unlit: Vec<(f64, [f64; 2])>,
    /// Spurs: metres along, and where.
    spurs: Vec<(f64, [f64; 2])>,
}

/// A client's warning rule (API.md, `crossings`): no light, and the crossed
/// street primary or above, 4 or more lanes, or 56 km/h or more.
pub(crate) fn unlit_busy(c: &Value) -> bool {
    if c["light"].as_bool().unwrap_or(false) {
        return false;
    }
    let class = c["class"].as_str().unwrap_or("");
    let class = class.strip_suffix("_link").unwrap_or(class);
    matches!(class, "primary" | "trunk" | "motorway") || c["lanes"].as_f64().is_some_and(|l| l >= 4.0) || c["maxspeed"].as_f64().is_some_and(|s| s >= 56.0)
}

fn measure(v: &Value) -> Measures {
    let line: Vec<[f64; 2]> = v["geometry"]["coordinates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| [c[0].as_f64().unwrap_or(0.0), c[1].as_f64().unwrap_or(0.0)])
        .collect();
    let cum = cumulative(&line);
    let at = |i: usize| cum.get(i).copied().unwrap_or(0.0);
    let mut busy = Vec::new();
    let mut busy_m = 0.0;
    for c in v["classes"].as_array().into_iter().flatten() {
        if c[3].as_str() != Some("busy") {
            continue;
        }
        let (a, b) = (c[0].as_u64().unwrap_or(0) as usize, c[1].as_u64().unwrap_or(0) as usize);
        let (a, b) = (a.min(line.len().saturating_sub(1)), b.min(line.len().saturating_sub(1)));
        busy_m += at(b) - at(a);
        busy.push(((at(a) + at(b)) / 2.0, line[a..=b].to_vec()));
    }
    let unlit = v["crossings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| unlit_busy(c))
        .map(|c| {
            let i = c["index"].as_u64().unwrap_or(0) as usize;
            let coord = [c["coord"][0].as_f64().unwrap_or(0.0), c["coord"][1].as_f64().unwrap_or(0.0)];
            (at(i), coord)
        })
        .collect();
    let spurs = spurs(&line);
    Measures {
        line,
        cum,
        busy_m,
        busy,
        unlit,
        spurs,
    }
}

/// Stretches ridden both ways in one route, from the line's geometry, as
/// the Explore bench finds them (`bench/explore_bench.py`, `spurs`): the
/// line sampled every 5 m, a sample doubled back when another 30 m or more
/// along it is within 6 m and heads the other way (cosine below -0.8), and
/// a run of those lasting 25 m one spur, counted at its outbound half.
/// Each: metres along where it starts, and the point there.
pub(crate) fn spurs(line: &[[f64; 2]]) -> Vec<(f64, [f64; 2])> {
    const STEP: f64 = 5.0;
    const NEAR: f64 = 6.0;
    const MIN_GAP: f64 = 30.0;
    const MIN_LEN: f64 = 25.0;
    if line.len() < 3 {
        return Vec::new();
    }
    let lat0 = (line.iter().map(|c| c[1]).sum::<f64>() / line.len() as f64).to_radians();
    let (kx, ky) = (111_320.0 * lat0.cos(), 110_540.0);
    let pts: Vec<(f64, f64)> = line.iter().map(|c| ((c[0] - line[0][0]) * kx, (c[1] - line[0][1]) * ky)).collect();
    // Samples: x, y, metres along.
    let mut s: Vec<(f64, f64, f64)> = vec![(pts[0].0, pts[0].1, 0.0)];
    let (mut carried, mut travelled) = (0.0, 0.0);
    for w in pts.windows(2) {
        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
        let seg = (x1 - x0).hypot(y1 - y0);
        let mut pos = STEP - carried;
        while pos <= seg {
            let t = pos / seg;
            s.push((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t, travelled + pos));
            pos += STEP;
        }
        carried = seg - (pos - STEP);
        travelled += seg;
    }
    let n = s.len();
    if n < 6 {
        return Vec::new();
    }
    let heads: Vec<(f64, f64)> = (0..n)
        .map(|i| {
            let (a, b) = (s[i.saturating_sub(2)], s[(i + 2).min(n - 1)]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let d = dx.hypot(dy);
            let d = if d == 0.0 { 1.0 } else { d };
            (dx / d, dy / d)
        })
        .collect();
    let cell = |v: f64| (v / NEAR).floor() as i64;
    let mut grid: std::collections::HashMap<(i64, i64), Vec<usize>> = std::collections::HashMap::new();
    for (i, &(x, y, _)) in s.iter().enumerate() {
        grid.entry((cell(x), cell(y))).or_default().push(i);
    }
    let mut partner: std::collections::BTreeMap<usize, Vec<usize>> = std::collections::BTreeMap::new();
    for (i, &(x, y, along)) in s.iter().enumerate() {
        let (cx, cy) = (cell(x), cell(y));
        for gx in cx - 1..=cx + 1 {
            for gy in cy - 1..=cy + 1 {
                for &j in grid.get(&(gx, gy)).into_iter().flatten() {
                    // Samples are 5 m apart, so a gap of exactly `MIN_GAP`
                    // is common, and rounding (Python's hypot isn't Rust's)
                    // can put it either side: it counts here, so this finds
                    // every spur the bench finds, and a few on the edge more.
                    if (s[j].2 - along).abs() < MIN_GAP - 1e-6 || (s[j].0 - x).hypot(s[j].1 - y) > NEAR + 1e-6 {
                        continue;
                    }
                    if heads[i].0 * heads[j].0 + heads[i].1 * heads[j].1 < -0.8 {
                        partner.entry(i).or_default().push(j);
                    }
                }
            }
        }
    }
    let mut runs: Vec<Vec<usize>> = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    for &i in partner.keys() {
        if run.last().is_some_and(|&l| i - l > 2) {
            runs.push(std::mem::take(&mut run));
        }
        run.push(i);
    }
    if !run.is_empty() {
        runs.push(run);
    }
    let cum = cumulative(line);
    let mut found = Vec::new();
    for run in runs {
        let (first, last) = (run[0], run[run.len() - 1]);
        // Runs are whole samples long, so a run of exactly `MIN_LEN` is
        // common, and rounding (Python's hypot isn't Rust's) can put it
        // either side: this counts it, as the bench does at least as often.
        if s[last].2 - s[first].2 + STEP < MIN_LEN - 1e-6 {
            continue;
        }
        let mut partners: Vec<usize> = run.iter().flat_map(|i| partner[i].iter().copied()).collect();
        partners.sort_unstable();
        if partners[partners.len() / 2] < first {
            continue;
        }
        let along = s[first].2;
        let idx = cum.iter().position(|&c| c >= along).unwrap_or(cum.len() - 1).saturating_sub(1);
        found.push((cum[idx], line[idx]));
    }
    found
}

/// Whether `p` is within `m` metres of any point of `pts`' segments.
fn near_line(p: [f64; 2], pts: &[[f64; 2]], m: f64) -> bool {
    let f = Fitter::new(p, None);
    pts.len() == 1 && haversine(p, pts[0]) <= m || (pts.len() > 1 && f.closest(pts, 0..=pts.len() - 1).0 <= m)
}

// ---------------------------------------------------------------- the request

/// A place that can be picked.
struct Cand {
    /// Its along row, as `/v1/places/along` answers it.
    row: Value,
    id: String,
    name: String,
    src: u64,
    worth: f64,
    outline: Option<Arc<Outline>>,
    point: [f64; 2],
    /// Metres along the plain route's line, and off it.
    at: f64,
    off: f64,
    leg: usize,
    /// Seconds passing it alone adds (0 when passed anyway).
    extra: f64,
    planned: bool,
    /// Its pricing route, for a leg past it alone.
    route: Option<(Route, Arc<Metric<'static>>)>,
}

/// A trip's legs as the route request planned them.
pub(crate) struct Trip<'a> {
    pub p: &'a Params,
    pub plan: &'a [&'a Map],
    pub metrics: &'a [Arc<Metric<'static>>],
    pub controls: &'a [SearchControl],
    pub ends: &'a [(Snap, Snap)],
    /// The trip's requested stops (start, waypoints, end): places within
    /// `within` of any stop (requested or snapped; to an outline's edge) are
    /// not planned past and don't count toward `max`, though they are still
    /// named as passed when the answered line passes within `within` of them.
    pub stops: &'a [[f64; 2]],
    pub ramp_crossings: bool,
    /// What everything past the plain route may settle (`pass_by::PASS_WORK`).
    pub work: pass_by::Work,
}

/// What `passPlaces` made of a request: the legs to answer (None: the
/// plain route's), the places to name, and the rest of its answer.
pub(crate) struct Outcome {
    pub legs: Option<Vec<(Route, Arc<Metric<'static>>)>>,
    named: Vec<Named>,
    dropped: Vec<Value>,
    budget: f64,
    plain: (f64, f64),
    unknown: Vec<String>,
    error: Option<&'static str>,
    pub snapshot: Option<Value>,
    /// The places' credits.
    pub credits: Vec<Value>,
    /// Settled past the plain route's searches.
    pub work: usize,
    /// The answered route's time, seconds.
    duration: f64,
    /// A loop's (#209): no time budget, and no place priced alone, so
    /// neither `budget` nor a place's `extraDuration` is answered.
    for_loop: bool,
}

struct Named {
    row: Value,
    outline: Option<Arc<Outline>>,
    point: [f64; 2],
    planned: bool,
    extra: f64,
}

/// The answer's legs, as `shape_legs_kept` takes them.
fn legs_of<'a>(trip: &Trip<'a>, routes: &'a [(Route, Arc<Metric<'static>>)]) -> Vec<Leg<'a>> {
    trip.plan
        .iter()
        .zip(routes)
        .map(|(map, (route, m))| Leg {
            g: map.g,
            m: m.as_ref(),
            crossings: &map.crossings,
            route,
        })
        .collect()
}

fn shaped(trip: &Trip, routes: &[(Route, Arc<Metric<'static>>)]) -> Value {
    shape_legs_kept(trip.p, &legs_of(trip, routes), trip.ramp_crossings, false, |_, _| {}).0
}

fn time(routes: &[(Route, Arc<Metric<'static>>)]) -> f64 {
    routes.iter().map(|(r, _)| r.time).sum()
}

/// The legs' lines joined, a shared stop once, and where each leg starts on it.
fn joined(routes: &[(Route, Arc<Metric<'static>>)]) -> (Vec<[f64; 2]>, Vec<usize>) {
    let mut line: Vec<[f64; 2]> = Vec::new();
    let mut starts = Vec::with_capacity(routes.len());
    for (r, _) in routes {
        let same = line.last().zip(r.coords.first()).is_some_and(|(a, b)| a[0] == b[0] && a[1] == b[1]);
        let skip = usize::from(same);
        starts.push(line.len().saturating_sub(skip));
        line.extend(r.coords.iter().skip(skip));
    }
    (line, starts)
}

/// The best set: at most `max` places, `APART_M` apart along the line,
/// whose extra times add up to no more than `budget`, with the most worth
/// less `PER_MINUTE` a minute. Indexes into `cands`, in order along the line.
fn pick(cands: &[Cand], max: usize, budget: f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..cands.len()).collect();
    order.sort_by(|&a, &b| cands[a].at.total_cmp(&cands[b].at).then(a.cmp(&b)));
    let value = |i: usize| cands[i].worth - PER_MINUTE * cands[i].extra / 60.0;
    let mut best: (f64, Vec<usize>) = (0.0, Vec::new());
    let mut chosen = Vec::new();
    #[allow(clippy::too_many_arguments)]
    fn go(
        k: usize,
        order: &[usize],
        cands: &[Cand],
        max: usize,
        budget: f64,
        spent: f64,
        worth: f64,
        chosen: &mut Vec<usize>,
        best: &mut (f64, Vec<usize>),
        value: &dyn Fn(usize) -> f64,
    ) {
        if worth > best.0 + 1e-9 {
            *best = (worth, chosen.clone());
        }
        if chosen.len() == max {
            return;
        }
        for (j, &i) in order.iter().enumerate().skip(k) {
            let c = &cands[i];
            if spent + c.extra > budget + 1e-9 || chosen.last().is_some_and(|&l| c.at - cands[l].at < APART_M) {
                continue;
            }
            chosen.push(i);
            go(j + 1, order, cands, max, budget, spent + c.extra, worth + value(i), chosen, best, value);
            chosen.pop();
        }
    }
    go(0, &order, cands, max, budget, 0.0, 0.0, &mut chosen, &mut best, &value);
    best.1
}

/// Why a plan failed its checks, and the planned place to let go.
#[allow(clippy::too_many_arguments)]
fn failed(
    ask: &Ask,
    budget: f64,
    plain: &Measures,
    plain_time: f64,
    route: &Measures,
    route_time: f64,
    planned: &[(usize, f64)],
    cands: &[Cand],
) -> Option<(&'static str, usize)> {
    // The planned place nearest along the line to `at`.
    let nearest = |at: f64| planned.iter().min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs())).map(|p| p.0);
    if route_time - plain_time > budget {
        // The one with the least worth for its time.
        let worst = planned.iter().map(|&(i, _)| i).min_by(|&a, &b| {
            let v = |i: usize| cands[i].worth - PER_MINUTE * cands[i].extra / 60.0;
            v(a).total_cmp(&v(b)).then(cands[b].extra.total_cmp(&cands[a].extra))
        });
        return worst.map(|i| (pass_by::TOO_COSTLY, i));
    }
    const SAME_M: f64 = 20.0;
    if ask.guard && route.busy_m > plain.busy_m + BUSY_SLACK_M {
        let new = route.busy.iter().find(|(_, pts)| {
            let mid = pts[pts.len() / 2];
            !plain.busy.iter().any(|(_, q)| near_line(mid, q, SAME_M))
        });
        let at = new.or(route.busy.first()).map_or(0.0, |b| b.0);
        return nearest(at).map(|i| (BUSY_STREETS, i));
    }
    if ask.guard && route.unlit.len() > plain.unlit.len() {
        let new = route.unlit.iter().find(|(_, p)| !plain.unlit.iter().any(|(_, q)| haversine(*p, *q) <= SAME_M));
        let at = new.or(route.unlit.first()).map_or(0.0, |c| c.0);
        return nearest(at).map(|i| (UNLIT_CROSSINGS, i));
    }
    let new: Vec<&(f64, [f64; 2])> = route
        .spurs
        .iter()
        .filter(|(_, p)| !plain.spurs.iter().any(|(_, q)| haversine(*p, *q) <= SAME_M))
        .collect();
    if let Some(s) = new.first() {
        return nearest(s.0).map(|i| (SPUR, i));
    }
    None
}

impl App {
    /// `passPlaces` on a route whose plain legs are `plain`.
    pub(crate) fn pass_places(&self, ask: &Ask, trip: &Trip, plain: &[(Route, Arc<Metric<'static>>)]) -> Result<Outcome, Problem> {
        let plain_time = time(plain);
        let plain_distance: f64 = plain.iter().map(|(r, _)| r.distance).sum();
        let budget = ask.budget(plain_time);
        let mut out = Outcome {
            legs: None,
            named: Vec::new(),
            dropped: Vec::new(),
            budget,
            plain: (plain_distance, plain_time),
            unknown: Vec::new(),
            error: None,
            snapshot: None,
            credits: Vec::new(),
            work: 0,
            duration: plain_time,
            for_loop: false,
        };
        let (line, starts) = joined(plain);
        let cum = cumulative(&line);
        // Where each leg ends along the line.
        let ends_m: Vec<f64> = (0..plain.len())
            .map(|i| starts.get(i + 1).map_or(*cum.last().unwrap_or(&0.0), |&s| cum[s]))
            .collect();
        let leg_at = |at: f64| ends_m.iter().position(|&e| at <= e).unwrap_or(plain.len() - 1);

        // Candidates, from the places of the region holding the start.
        let Some(source) = &self.place_source else { return Ok(out) };
        let qualifies = |score: Option<f64>, quality: Option<f64>| ask.qualifies(score, quality);
        let along = AlongAsk {
            corridor: ask.corridor,
            limit: ALONG_LIMIT,
            interests: &ask.interests,
            exclude: &ask.exclude,
            only: ask.only.as_deref(),
            chains: ask.chains,
            every: ask.only.is_some() && ask.interests.is_empty(),
            qualifies: &qualifies,
        };
        let along = match source.along(&line, &along) {
            Ok(Some(a)) => a,
            Ok(None) => return Ok(out),
            Err(code) => {
                out.error = Some(code);
                return Ok(out);
            }
        };
        out.snapshot = Some(along.stamp);
        let found = match along.found {
            Ok(found) => found,
            Err(code) => {
                out.error = Some(code);
                return Ok(out);
            }
        };
        out.unknown = found.unknown;
        let credits = found.credits;
        let mut stops: Vec<[f64; 2]> = trip.stops.to_vec();
        for (a, b) in trip.ends {
            stops.push(a.point);
            stops.push(b.point);
        }
        struct StopPlace {
            row: Value,
            src: u64,
            outline: Option<Arc<Outline>>,
            point: [f64; 2],
            fitter: Fitter,
        }
        let mut stop_places: Vec<StopPlace> = Vec::new();
        let mut cands: Vec<Cand> = Vec::new();
        for p in found.places {
            // Keep `only` even if a source ignores the field.
            if let Some(only) = &ask.only
                && !only.iter().any(|id| id == &p.id)
            {
                continue;
            }
            let outline = p.outline.and_then(|o| Outline::new(p.point, o)).map(Arc::new);
            let fitter = Fitter::new(p.point, outline.as_deref());
            // A place within `within` of the start, a stop or the end (to its
            // outline's edge, not merely inside it) is not planned past and
            // doesn't count toward `max`, but is still named when passed.
            if stops.iter().any(|&q| fitter.to_edge(q, ask.within) <= ask.within) {
                stop_places.push(StopPlace {
                    row: p.row,
                    src: p.sources,
                    outline,
                    point: p.point,
                    fitter,
                });
                continue;
            }
            let (at, off, _) = fitter.on_line(&line, &cum);
            cands.push(Cand {
                id: p.id,
                name: p.name,
                src: p.sources,
                worth: ask.worth(p.score, p.quality),
                outline,
                point: p.point,
                at,
                off,
                leg: leg_at(at),
                extra: 0.0,
                planned: false,
                route: None,
                row: p.row,
            });
        }
        // Best first: worth, then nearer, then id.
        cands.sort_by(|a, b| b.worth.total_cmp(&a.worth).then(a.off.total_cmp(&b.off)).then(a.id.cmp(&b.id)));
        let mut anyway: Vec<Cand> = Vec::new();
        let mut others: Vec<Cand> = Vec::new();
        for c in cands {
            if c.off <= ask.within {
                if anyway.len() < ANYWAY {
                    anyway.push(c);
                }
            } else {
                others.push(c);
            }
        }
        // The shortlist: rough cost out and back, at the plain route's speed.
        let speed = if plain_time > 0.0 { plain_distance / plain_time } else { 1.0 };
        others.retain(|c| 2.0 * (c.off - ask.within).max(0.0) / speed <= budget);
        others.truncate(SHORTLIST);

        // Work: pass-by's allowance less the plain searches, half for pricing.
        let plain_used: usize = trip.controls.iter().map(|c| c.work.used()).sum();
        let allowance = trip.work.total.saturating_sub(plain_used).max(trip.work.floor);
        let pricing = trip.controls[0].beside(allowance / 2);
        let leg_control = |shared: &SearchControl, leg: usize| {
            let mut c = shared.clone();
            c.max_settled = trip.controls[leg].max_settled;
            c
        };
        let mut priced: Vec<Cand> = Vec::new();
        for mut c in others {
            // Stop once `max` in hand beat the next even at no cost.
            let mut hand: Vec<f64> = anyway
                .iter()
                .map(|a| a.worth)
                .chain(priced.iter().map(|p| p.worth - PER_MINUTE * p.extra / 60.0))
                .collect();
            hand.sort_by(|a, b| b.total_cmp(a));
            if hand.len() >= ask.max && hand[ask.max - 1] >= c.worth {
                break;
            }
            if pricing.work.exhausted() {
                break;
            }
            let (map, m, (a, b)) = (trip.plan[c.leg], &trip.metrics[c.leg], &trip.ends[c.leg]);
            let Some(pass) = pass_for(map, m, c.outline.as_deref(), c.point, ask.within - PLANNED_MARGIN_M, a, b) else {
                continue;
            };
            let ctl = leg_control(&pricing, c.leg);
            if let (Some((route, rm)), _) = map.passing_route(m, a, b, &ctl, std::slice::from_ref(&pass))? {
                c.extra = (route.time - plain[c.leg].0.time).max(0.0);
                c.planned = true;
                c.route = Some((route, rm));
                priced.push(c);
            }
        }
        out.work += pricing.work.used();

        let mut cands: Vec<Cand> = anyway;
        cands.extend(priced);
        let picked = pick(&cands, ask.max, budget);
        let named = |keep: &[usize], cands: &[Cand]| -> Vec<Named> {
            keep.iter()
                .map(|&i| Named {
                    row: cands[i].row.clone(),
                    outline: cands[i].outline.clone(),
                    point: cands[i].point,
                    planned: cands[i].planned,
                    extra: cands[i].extra,
                })
                .collect()
        };
        let add_stop_places = |out: &mut Outcome, ans_line: &[[f64; 2]], ans_cum: &[f64]| -> u64 {
            let mut src = 0u64;
            for s in &stop_places {
                if s.fitter.on_line(ans_line, ans_cum).1 <= ask.within {
                    out.named.push(Named {
                        row: s.row.clone(),
                        outline: s.outline.clone(),
                        point: s.point,
                        planned: false,
                        extra: 0.0,
                    });
                    src |= s.src;
                }
            }
            src
        };
        let finish_plain = |out: &mut Outcome, keep: &[usize], dropped: &[(usize, &'static str)], cands: &[Cand]| {
            let kept: Vec<usize> = keep.iter().copied().filter(|&i| !cands[i].planned).collect();
            out.named = named(&kept, cands);
            out.dropped = dropped
                .iter()
                .map(|&(i, why)| json!({"id": cands[i].id, "name": cands[i].name, "reason": why}))
                .collect();
            let src = kept.iter().fold(0u64, |s, &i| s | cands[i].src) | add_stop_places(out, &line, &cum);
            out.credits = credits(src);
        };
        if !picked.iter().any(|&i| cands[i].planned) {
            finish_plain(&mut out, &picked, &[], &cands);
            return Ok(out);
        }

        // Plan past the picks, check, and plan again without one at most `REPLANS` times.
        let planning = trip.controls[0].beside(allowance.saturating_sub(pricing.work.used()).max(allowance / 2));
        let (result, mut keep, mut dropped) = plan_past(ask, trip, plain, &cands, &picked, budget, &planning)?;
        out.work += planning.work.used();
        match result {
            Some(legs) => {
                keep.retain(|i| !dropped.iter().any(|d| d.0 == *i));
                out.named = named(&keep, &cands);
                out.dropped = dropped
                    .iter()
                    .map(|&(i, why)| json!({"id": cands[i].id, "name": cands[i].name, "reason": why}))
                    .collect();
                let (ans_line, _) = joined(&legs);
                let ans_cum = cumulative(&ans_line);
                let src = keep.iter().fold(0u64, |s, &i| s | cands[i].src) | add_stop_places(&mut out, &ans_line, &ans_cum);
                out.credits = credits(src);
                out.duration = time(&legs);
                out.legs = Some(legs);
            }
            None => {
                // The plain route passes every place it passed anyway.
                dropped.retain(|d| cands[d.0].planned);
                finish_plain(&mut out, &picked, &dropped, &cands);
            }
        }
        Ok(out)
    }
}

/// Plans past `picked` (indexes into `cands`), checks the route as the
/// client sees it, and plans again without one place at most `REPLANS`
/// times: the legs past the places kept (None: the plain route's), the
/// places kept, and those let go, with why. Searches on `planning`.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn plan_past(
    ask: &Ask,
    trip: &Trip,
    plain: &[(Route, Arc<Metric<'static>>)],
    cands: &[Cand],
    picked: &[usize],
    budget: f64,
    planning: &SearchControl,
) -> Result<(Option<Vec<(Route, Arc<Metric<'static>>)>>, Vec<usize>, Vec<(usize, &'static str)>), Problem> {
    let leg_control = |leg: usize| {
        let mut c = planning.clone();
        c.max_settled = trip.controls[leg].max_settled;
        c
    };
    let plain_measures = measure(&shaped(trip, plain));
    let mut replans = 0;
    let mut keep: Vec<usize> = picked.to_vec();
    let mut dropped: Vec<(usize, &'static str)> = Vec::new();
    let plain_time = time(plain);
    let result = loop {
        let mut legs: Vec<(Route, Arc<Metric<'static>>)> = Vec::with_capacity(plain.len());
        let mut ok = true;
        for (leg, plain_leg) in plain.iter().enumerate() {
            let here: Vec<usize> = keep.iter().copied().filter(|&i| cands[i].leg == leg).collect();
            if here.is_empty() {
                legs.push(plain_leg.clone());
                continue;
            }
            if let [only] = here[..]
                && let Some(r) = &cands[only].route
            {
                legs.push(r.clone());
                continue;
            }
            let (map, m, (a, b)) = (trip.plan[leg], &trip.metrics[leg], &trip.ends[leg]);
            let mut passes = Vec::new();
            let mut with: Vec<usize> = Vec::new();
            for &i in &here {
                let c = &cands[i];
                let within = if c.planned { ask.within - PLANNED_MARGIN_M } else { ask.within };
                match pass_for(map, m, c.outline.as_deref(), c.point, within, a, b) {
                    Some(p) => {
                        passes.push(p);
                        with.push(i);
                    }
                    None => dropped.push((i, pass_by::UNREACHABLE)),
                }
            }
            let ctl = leg_control(leg);
            let (found, why) = map.passing_route(m, a, b, &ctl, &passes)?;
            if planning.work.exhausted() {
                ok = false;
                break;
            }
            for (&i, why) in with.iter().zip(why) {
                if why.is_some() {
                    dropped.push((i, pass_by::UNREACHABLE));
                }
            }
            legs.push(found.unwrap_or_else(|| plain_leg.clone()));
        }
        if !ok {
            // Out of work: the plain route, the planned places let go.
            for &i in &keep {
                if cands[i].planned && !dropped.iter().any(|d| d.0 == i) {
                    dropped.push((i, WORK));
                }
            }
            break None;
        }
        keep.retain(|i| !dropped.iter().any(|d| d.0 == *i));
        if !keep.iter().any(|&i| cands[i].planned) {
            break None;
        }
        let v = shaped(trip, &legs);
        let m = measure(&v);
        let planned: Vec<(usize, f64)> = keep
            .iter()
            .copied()
            .filter(|&i| cands[i].planned)
            .map(|i| {
                let c = &cands[i];
                (i, Fitter::new(c.point, c.outline.as_deref()).on_line(&m.line, &m.cum).0)
            })
            .collect();
        match failed(ask, budget, &plain_measures, plain_time, &m, time(&legs), &planned, cands) {
            None => break Some(legs),
            Some((why, i)) if replans < REPLANS => {
                replans += 1;
                dropped.push((i, why));
                keep.retain(|&k| k != i);
                if !keep.iter().any(|&k| cands[k].planned) {
                    break None;
                }
            }
            Some((why, _)) => {
                for &i in &keep {
                    if cands[i].planned {
                        dropped.push((i, why));
                    }
                }
                break None;
            }
        }
    };
    Ok((result, keep, dropped))
}

/// A place as a pass-by point on a leg from `a` to `b`: at its outline's
/// edge where it has one, else at its point. None where no stretch the leg
/// can ride passes it.
fn pass_for(map: &Map, m: &Arc<Metric<'static>>, outline: Option<&Outline>, point: [f64; 2], within: f64, a: &Snap, b: &Snap) -> Option<Pass> {
    if !map.holds(point) {
        return None;
    }
    let pass = match outline {
        Some(o) => outline_pass(&map.snapper, map.g, m, o, within),
        None => Pass::near(&map.snapper, map.g, m, point, within),
    }
    .through(map.g, m, a, b);
    (!pass.is_empty()).then_some(pass)
}

impl Outcome {
    /// The answer's `passPlaces`, on its line as answered (`out`'s
    /// `geometry`, before park names add points; they move `index` after).
    pub(crate) fn answer(&self, out: &Value, within: f64) -> Value {
        let m = measure(out);
        let mut places = Vec::new();
        let mut dropped = self.dropped.clone();
        for n in &self.named {
            let (at, off, left) = Fitter::new(n.point, n.outline.as_deref()).on_line(&m.line, &m.cum);
            if off > within + 0.5 {
                // The search passes it on its own measure; the answer's
                // simplified line doesn't, by a metre or so.
                eprintln!("pass places: a place planned past is {off:.1} m off the answered line");
                dropped.push(json!({"id": n.row["id"], "name": n.row["name"], "reason": pass_by::UNREACHABLE}));
                continue;
            }
            let mut row = n.row.clone();
            row["at"] = json!(at.max(0.0).round() as i64);
            row["off"] = json!(off.max(0.0).round() as i64);
            row["side"] = json!(if left { "left" } else { "right" });
            let k = m.cum.partition_point(|&c| c < at);
            let index = [k.saturating_sub(1), k.min(m.cum.len().saturating_sub(1))]
                .into_iter()
                .min_by(|&x, &y| (m.cum[x] - at).abs().total_cmp(&(m.cum[y] - at).abs()))
                .unwrap_or(0);
            row["index"] = json!(index);
            row["planned"] = json!(n.planned);
            if n.planned && !self.for_loop {
                row["extraDuration"] = json!(n.extra.round() as i64);
            }
            places.push((at, row));
        }
        places.sort_by(|a, b| a.0.total_cmp(&b.0));
        let duration = self.duration;
        let mut v = json!({
            "places": places.into_iter().map(|p| p.1).collect::<Vec<_>>(),
            "dropped": dropped,
            "extraDuration": (duration - self.plain.1).max(0.0).round() as i64,
            "budget": self.budget.round() as i64,
            "plain": {"distance": self.plain.0.round() as i64, "duration": self.plain.1.round() as i64},
            "unknown": self.unknown,
        });
        if self.for_loop {
            v.as_object_mut().expect("an object").remove("budget");
        }
        if let Some(e) = self.error {
            v["error"] = json!(e);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(worth: f64, extra: f64, at: f64) -> Cand {
        Cand {
            row: json!({}),
            id: format!("p{at}"),
            name: String::new(),
            src: 0,
            worth,
            outline: None,
            point: [0.0, 0.0],
            at,
            off: 0.0,
            leg: 0,
            extra,
            planned: extra > 0.0,
            route: None,
        }
    }

    /// A trip's measures for `failed`: a straight line east, 1 km.
    fn measures(busy: &[(f64, f64)], unlit: &[f64], spurs: &[f64]) -> Measures {
        let k = 1.0 / (111_320.0 * 38.6f64.to_radians().cos());
        let p = |m: f64| [-90.0 + m * k, 38.6];
        let line: Vec<[f64; 2]> = (0..=10).map(|i| p(i as f64 * 100.0)).collect();
        let cum = cumulative(&line);
        Measures {
            busy_m: busy.iter().map(|b| b.1 - b.0).sum(),
            busy: busy.iter().map(|&(a, b)| ((a + b) / 2.0, vec![p(a), p(b)])).collect(),
            unlit: unlit.iter().map(|&m| (m, p(m))).collect(),
            spurs: spurs.iter().map(|&m| (m, p(m))).collect(),
            line,
            cum,
        }
    }

    #[test]
    fn a_failed_check_lets_go_of_the_place_nearest_its_cause() {
        let ask = PassPlaces::default().check(false).unwrap();
        // Two planned places, at 200 m and 800 m along; worth 9 for 60 s, 7 for 30 s.
        let cands = vec![cand(9.0, 60.0, 200.0), cand(7.0, 30.0, 800.0)];
        let planned = [(0, 200.0), (1, 800.0)];
        let plain = measures(&[(0.0, 100.0)], &[500.0], &[]);
        let fine = measures(&[(0.0, 120.0)], &[500.0], &[]);
        assert_eq!(failed(&ask, 300.0, &plain, 600.0, &fine, 690.0, &planned, &cands), None);
        // Over the budget: the one with the least worth for its time (7 - 0.25 against 9 - 0.5).
        assert_eq!(
            failed(&ask, 60.0, &plain, 600.0, &fine, 690.0, &planned, &cands),
            Some((pass_by::TOO_COSTLY, 1))
        );
        // 26 m more on busy streets, a new stretch at 700-726 m: the place at 800 m.
        let busier = measures(&[(0.0, 100.0), (700.0, 726.0)], &[500.0], &[]);
        assert_eq!(failed(&ask, 300.0, &plain, 600.0, &busier, 690.0, &planned, &cands), Some((BUSY_STREETS, 1)));
        // ... but not when the guard is off (on foot, by default).
        let walk = PassPlaces::default().check(true).unwrap();
        assert_eq!(failed(&walk, 300.0, &plain, 600.0, &busier, 690.0, &planned, &cands), None);
        // A new unlit busy crossing at 250 m: the place at 200 m.
        let crossing = measures(&[(0.0, 100.0)], &[250.0, 500.0], &[]);
        assert_eq!(
            failed(&ask, 300.0, &plain, 600.0, &crossing, 690.0, &planned, &cands),
            Some((UNLIT_CROSSINGS, 0))
        );
        // A spur the plain route hasn't got, on foot too: the nearest place.
        let spur = measures(&[(0.0, 100.0)], &[500.0], &[650.0]);
        assert_eq!(failed(&walk, 300.0, &plain, 600.0, &spur, 690.0, &planned, &cands), Some((SPUR, 1)));
        // One the plain route has too is no cause.
        let both = measures(&[(0.0, 100.0)], &[500.0], &[650.0]);
        assert_eq!(failed(&walk, 300.0, &both, 600.0, &spur, 690.0, &planned, &cands), None);
    }

    /// The hierarchy tests' town, a Safer trip across it, planned plain.
    struct Town {
        app: App,
        p: Params,
        a: [f64; 2],
        b: [f64; 2],
    }

    fn town_trip() -> Town {
        let g = crate::hierarchy_tests::town();
        let app = App::of(Map::new(g));
        let p = app.builtin("bike", "safer");
        Town {
            app,
            p,
            a: crate::support::at(g, 3, 0.4).point,
            b: crate::support::at(g, 200, 0.6).point,
        }
    }

    /// Midway along a stretch beside the route (sharing a junction with it, off it).
    fn beside(map: &Map, m: &Metric, r: &Route) -> [f64; 2] {
        let g = map.g;
        let on: std::collections::HashSet<u32> = r.pieces.iter().map(|p| p.de >> 1).collect();
        let n = r.pieces.len();
        let e = (1..n - 1)
            .flat_map(|i| g.out_arcs(g.head(r.pieces[i].de)).iter().map(|&de| de >> 1))
            .find(|e| !on.contains(e) && (m.usable(e * 2) || m.usable(e * 2 + 1)))
            .expect("a stretch beside the route");
        crate::support::at(g, e, 0.5).point
    }

    #[test]
    fn planned_places_are_let_go_unreachable_out_of_work_or_too_costly() {
        let t = town_trip();
        let map = &t.app.maps[0];
        let m = map.metric(&t.p);
        let (sa, sb) = (map.snap_point(&m, t.a).unwrap(), map.snap_point(&m, t.b).unwrap());
        let control = SearchControl::request();
        let leg = control.for_leg();
        let lm = map.leg_metric(&m, &sa, &sb);
        let plain = vec![map.search_capped_controlled(&lm, &sa, &sb, &leg).unwrap()];
        let plan = [map];
        let ends = [(sa, sb)];
        let stops = [t.a, t.b];
        let trip = Trip {
            p: &t.p,
            plan: &plan,
            metrics: std::slice::from_ref(&lm),
            controls: std::slice::from_ref(&leg),
            ends: &ends,
            stops: &stops,
            ramp_crossings: false,
            work: pass_by::PASS_WORK,
        };
        let ask = PassPlaces {
            within: Some(15.0),
            ..Default::default()
        }
        .check(false)
        .unwrap();
        let near = beside(map, &lm, &plain[0].0);
        let mut c = cand(9.0, 30.0, 500.0);
        c.point = near;
        // Off the map: nothing passes it.
        let mut lost = cand(9.0, 30.0, 900.0);
        lost.point = [40.0, 40.0];
        let cands = vec![c, lost];
        let lots = leg.beside(5_000_000);
        // The place beside the route is passed, the lost one let go.
        let (legs, keep, dropped) = plan_past(&ask, &trip, &plain, &cands, &[0, 1], 1800.0, &lots).unwrap();
        assert!(legs.is_some());
        assert_eq!((keep, dropped), (vec![0], vec![(1, pass_by::UNREACHABLE)]));
        // With no work to plan on: the plain route, the planned place let go.
        let (legs, _, dropped) = plan_past(&ask, &trip, &plain, &cands, &[0], 1800.0, &leg.beside(1)).unwrap();
        assert!(legs.is_none());
        assert_eq!(dropped, vec![(0, WORK)]);
        // With no budget: too costly.
        let (legs, _, dropped) = plan_past(&ask, &trip, &plain, &cands, &[0], 0.0, &lots).unwrap();
        assert!(legs.is_none());
        assert_eq!(dropped, vec![(0, pass_by::TOO_COSTLY)]);
    }

    #[test]
    fn drives_are_refused() {
        let e = refuse(true, &[]).unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (400, "Passing places is for trips by bike and on foot."));
        assert!(refuse(false, &[]).is_ok());
    }

    #[test]
    fn only_checks_bounds_and_id_shapes() {
        let check = |only: Option<Vec<String>>| {
            PassPlaces { only, ..Default::default() }
                .check(false)
                .map(|a| a.only)
                .map_err(|e| (e.status, e.message))
        };
        assert_eq!(check(None), Ok(None));
        assert_eq!(check(Some(vec!["a".into()])), Ok(Some(vec!["a".into()])));
        assert!(check(Some((0..100).map(|i| format!("p{i}")).collect())).is_ok());
        assert_eq!(check(Some(vec![])), Err((400, "passPlaces.only needs at least one id.".into())));
        assert_eq!(
            check(Some((0..101).map(|i| format!("p{i}")).collect())),
            Err((400, "passPlaces can list up to 100 ids in only.".into()))
        );
        assert_eq!(
            check(Some(vec!["".into()])),
            Err((400, "Couldn't read that request: only is a list of ids of 1 to 128 characters.".into()))
        );
        assert_eq!(
            check(Some(vec!["x".repeat(129)])),
            Err((400, "Couldn't read that request: only is a list of ids of 1 to 128 characters.".into()))
        );
        // When `only` is set, default floors don't apply; explicit floors still do.
        let only_default = PassPlaces {
            only: Some(vec!["a".into()]),
            ..Default::default()
        }
        .check(false)
        .unwrap();
        assert!(only_default.qualifies(Some(4.0), None));
        assert!(only_default.qualifies(None, Some(2.0)));
        assert!(only_default.qualifies(None, None));
        let only_score = PassPlaces {
            only: Some(vec!["a".into()]),
            min_detour_score: Some(5.0),
            ..Default::default()
        }
        .check(false)
        .unwrap();
        assert!(!only_score.qualifies(Some(4.0), Some(9.0)));
        assert!(only_score.qualifies(Some(5.0), None));
        let only_quality = PassPlaces {
            only: Some(vec!["a".into()]),
            min_quality: Some(6.0),
            ..Default::default()
        }
        .check(false)
        .unwrap();
        assert!(!only_quality.qualifies(Some(9.0), Some(5.0)));
        assert!(only_quality.qualifies(None, Some(6.0)));
    }

    #[test]
    fn the_pick_weighs_worth_against_time() {
        // A 9 a minute away beats a 6 passed anyway only by more than 1.5.
        let c = vec![cand(6.0, 0.0, 0.0), cand(9.0, 60.0, 500.0), cand(7.0, 600.0, 1000.0)];
        assert_eq!(pick(&c, 1, 300.0), vec![1]);
        // Two: the free one and the cheap one; the costly one is over the budget.
        assert_eq!(pick(&c, 3, 300.0), vec![0, 1]);
        // A bigger budget takes the costly one too: 7 - 5 = 2 is still worth it.
        assert_eq!(pick(&c, 3, 900.0), vec![0, 1, 2]);
        // Never two within 180 m along the line.
        let near = vec![cand(8.0, 0.0, 0.0), cand(9.0, 0.0, 100.0)];
        assert_eq!(pick(&near, 3, 300.0), vec![1]);
        // A place worth less than its time is never picked.
        assert!(pick(&[cand(6.0, 900.0, 0.0)], 3, 1800.0).is_empty());
    }

    #[test]
    fn the_budget_is_the_greater_capped() {
        let ask = PassPlaces::default().check(false).unwrap();
        assert_eq!(ask.budget(600.0), 300.0);
        assert_eq!(ask.budget(3000.0), 450.0);
        assert_eq!(ask.budget(20_000.0), 1800.0);
        let only_share = PassPlaces {
            max_extra_duration: Some(0.0),
            ..Default::default()
        }
        .check(false)
        .unwrap();
        assert_eq!(only_share.budget(600.0), 90.0);
        let only_seconds = PassPlaces {
            max_extra_share: Some(0.0),
            max_extra_duration: Some(120.0),
            ..Default::default()
        }
        .check(true)
        .unwrap();
        assert_eq!(only_seconds.budget(6000.0), 120.0);
        assert!(!only_seconds.guard);
        assert_eq!(only_seconds.corridor, 200.0);
    }

    #[test]
    fn spurs_are_found_as_the_bench_finds_them() {
        // 100 m east, then back 60 m on a line 3 m to the north: one spur.
        let k = 1.0 / (111_320.0 * 38.6f64.to_radians().cos());
        let y = 3.0 / 110_540.0;
        let line = vec![
            [-90.0, 38.6],
            [-90.0 + 100.0 * k, 38.6],
            [-90.0 + 100.0 * k, 38.6 + y],
            [-90.0 + 40.0 * k, 38.6 + y],
        ];
        assert_eq!(spurs(&line).len(), 1);
        // Straight on: none.
        assert!(spurs(&[[-90.0, 38.6], [-90.0 + 300.0 * k, 38.6], [-90.0 + 600.0 * k, 38.6]]).is_empty());
    }

    #[test]
    fn the_warning_rule() {
        assert!(unlit_busy(&json!({"light": false, "class": "primary_link", "lanes": 2, "maxspeed": null})));
        assert!(unlit_busy(&json!({"light": false, "class": "secondary", "lanes": 4, "maxspeed": null})));
        assert!(unlit_busy(&json!({"light": false, "class": "secondary", "lanes": 2, "maxspeed": 56.3})));
        assert!(!unlit_busy(&json!({"light": true, "class": "trunk", "lanes": 6, "maxspeed": 72})));
        assert!(!unlit_busy(&json!({"light": false, "class": "secondary", "lanes": 2, "maxspeed": 48.3})));
    }

    #[test]
    fn an_outline_is_measured_to_its_edge() {
        // A 200 m square; a point 30 m outside its east edge, and one inside.
        let (kx, ky) = (1.0 / (111_320.0 * 38.6f64.to_radians().cos()), 1.0 / 110_540.0);
        let sq = |x: f64, y: f64| [-90.0 + x * kx, 38.6 + y * ky];
        let ring = vec![sq(0.0, 0.0), sq(200.0, 0.0), sq(200.0, 200.0), sq(0.0, 200.0), sq(0.0, 0.0)];
        let o = Outline::new(sq(100.0, 100.0), vec![vec![ring]]).unwrap();
        let f = Fitter::new(o.point, Some(&o));
        let outside = sq(230.0, 100.0);
        assert!((f.fit(outside, outside, f64::INFINITY).1 - 30.0).abs() < 0.5);
        let inside = sq(50.0, 50.0);
        assert_eq!(f.fit(inside, inside, f64::INFINITY).1, 0.0);
        assert!((f.to_edge(inside, f64::INFINITY) - 50.0).abs() < 0.5);
        assert!((f.to_edge(outside, f64::INFINITY) - 30.0).abs() < 0.5);
        assert!((o.radius - 141.4).abs() < 1.0, "{}", o.radius);
    }
}
