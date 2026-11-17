//! Offline /v1/annotate bench (#83): plans routes, sends their own lines and
//! perturbed copies back through the real router, and scores the answers
//! against the planned route's. No listener or network.
//!
//! cargo run --release -p sidewinder-server --example annotate_bench -- \
//!   <graph> <label> <lng> <lat> <random trips> [trips.json ...] > rows.jsonl
//!
//! Each planned trip (the files' trips, then seeded random ones within 6 km
//! of the centre, 1.5-6 km long) is planned by bike and on foot (Calm), then
//! annotated as: `roundtrip` (the answer's own coords, elevation included),
//! `noise5`/`noise10`/`noise15` (a 1 Hz-like track every 5 m with correlated
//! GPS-like error of that RMS, in metres), `thin50` (a point every 50 m),
//! `detour` (a two-leg route through a path near the middle, its own line),
//! and `offnet` (200 m in the middle moved 80 m sideways). One JSON row per
//! case on stdout; a summary on stderr.
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::geo::haversine;
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::snap::Snapper;
use sidewinder_server::{App, RouteBody, router};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    /// A standard normal, by Box-Muller.
    fn normal(&mut self) -> f64 {
        let (u, v) = (self.next().max(1e-12), self.next());
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    }
}

fn line_of(v: &Value) -> Vec<[f64; 2]> {
    v["geometry"]["coordinates"]
        .as_array()
        .map_or(Vec::new(), |a| a.iter().map(|p| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()]).collect())
}

fn cumulative(line: &[[f64; 2]]) -> Vec<f64> {
    let mut out = vec![0.0];
    for w in line.windows(2) {
        out.push(out.last().unwrap() + haversine(w[0], w[1]));
    }
    out
}

fn at_along(line: &[[f64; 2]], cum: &[f64], d: f64) -> [f64; 2] {
    let i = cum.partition_point(|&c| c < d).clamp(1, line.len() - 1);
    let span = cum[i] - cum[i - 1];
    let f = if span > 0.0 { ((d - cum[i - 1]) / span).clamp(0.0, 1.0) } else { 0.0 };
    sidewinder_core::geo::interpolate(line[i - 1], line[i], f)
}

/// Points every `step` metres along the line, and its last.
fn resample(line: &[[f64; 2]], step: f64) -> Vec<[f64; 2]> {
    let cum = cumulative(line);
    let total = *cum.last().unwrap();
    let mut out: Vec<[f64; 2]> = (0..)
        .map(|k| k as f64 * step)
        .take_while(|&d| d < total)
        .map(|d| at_along(line, &cum, d))
        .collect();
    out.push(*line.last().unwrap());
    out
}

/// Metres east and north to degrees at a latitude.
fn moved(p: [f64; 2], east: f64, north: f64) -> [f64; 2] {
    [p[0] + east / (p[1].to_radians().cos() * 111_320.0), p[1] + north / 110_540.0]
}

/// GPS-like error: a smooth wander (correlation about 50 m) with this RMS in metres.
fn noisy(line: &[[f64; 2]], rms: f64, rng: &mut Rng) -> Vec<[f64; 2]> {
    let pts = resample(line, 5.0);
    let rho: f64 = 0.9;
    let axis = rms / 2f64.sqrt();
    let kick = axis * (1.0 - rho * rho).sqrt();
    let (mut x, mut y) = (rng.normal() * axis, rng.normal() * axis);
    pts.iter()
        .map(|&p| {
            x = rho * x + kick * rng.normal();
            y = rho * y + kick * rng.normal();
            moved(p, x, y)
        })
        .collect()
}

/// 200 m in the middle moved `by` metres to the left of the line's way, with
/// 20 m ramps; and the along range it covers.
fn off_network(line: &[[f64; 2]], by: f64) -> (Vec<[f64; 2]>, (f64, f64)) {
    let pts = resample(line, 5.0);
    let cum = cumulative(&pts);
    let total = *cum.last().unwrap();
    let (a, b) = (total / 2.0 - 100.0, total / 2.0 + 100.0);
    let out = pts
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            let d = cum[i];
            let w = if d < a || d > b { 0.0 } else { ((d - a) / 20.0).min((b - d) / 20.0).min(1.0) };
            if w == 0.0 {
                return p;
            }
            let (q, r) = (pts[i.saturating_sub(4)], pts[(i + 4).min(pts.len() - 1)]);
            let k = q[1].to_radians().cos();
            let (dx, dy) = ((r[0] - q[0]) * k * 111_320.0, (r[1] - q[1]) * 110_540.0);
            let n = dx.hypot(dy).max(1e-9);
            moved(p, -dy / n * by * w, dx / n * by * w)
        })
        .collect();
    (out, (a, b))
}

struct Crossing {
    coord: [f64; 2],
    street: String,
    kind: String,
    light: bool,
}

fn crossings(v: &Value) -> Vec<Crossing> {
    v["crossings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Crossing {
            coord: [c["coord"][0].as_f64().unwrap(), c["coord"][1].as_f64().unwrap()],
            street: c["street"].as_str().unwrap_or("").to_string(),
            kind: c["kind"].as_str().unwrap_or("").to_string(),
            light: c["light"].as_bool().unwrap_or(false),
        })
        .collect()
}

/// Planned crossings found (same kind and street, within 30 m), of those
/// planned; and the same found among the annotated; and lights agreeing;
/// and the ones missed and extra, for reading.
fn score(planned: &[Crossing], found: &[Crossing]) -> (usize, usize, usize, usize, Vec<Value>) {
    let mut used = vec![false; found.len()];
    let (mut hit, mut lit) = (0, 0);
    let mut odd = Vec::new();
    for p in planned {
        let best = found
            .iter()
            .enumerate()
            .filter(|(i, f)| !used[*i] && f.kind == p.kind && f.street == p.street && haversine(f.coord, p.coord) <= 30.0)
            .min_by(|a, b| haversine(a.1.coord, p.coord).total_cmp(&haversine(b.1.coord, p.coord)));
        if let Some((i, f)) = best {
            used[i] = true;
            hit += 1;
            lit += usize::from(f.light == p.light);
        } else {
            odd.push(json!({"missed": p.street, "kind": p.kind, "coord": p.coord}));
        }
    }
    for (f, _) in found.iter().zip(&used).filter(|(_, u)| !**u) {
        odd.push(json!({"extra": f.street, "kind": f.kind, "coord": f.coord}));
    }
    (planned.len(), found.len(), hit, lit, odd)
}

/// Infra spans whose ends are the same point say nothing: a route can start
/// or end on a stretch for no distance.
fn spans(v: &Value, coords: &[[f64; 2]]) -> Vec<Value> {
    v["infra"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| {
            let (a, b) = (s[0].as_u64().unwrap() as usize, s[1].as_u64().unwrap() as usize);
            coords.get(a) != coords.get(b)
        })
        .cloned()
        .collect()
}

async fn post(app: &Arc<App>, path: &str, body: &Value) -> anyhow::Result<(u16, Value, f64)> {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?;
    let started = Instant::now();
    let response = router(app.clone()).oneshot(req).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 64 << 20).await?;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok((status, serde_json::from_slice(&bytes)?, ms))
}

/// A point on the middle of a path, 150-600 m from the route's middle and
/// off it, in a park when the map has areas.
fn path_near(g: &Graph, snapper: &Snapper, m: &Metric, line: &[[f64; 2]]) -> Option<[f64; 2]> {
    let cum = cumulative(line);
    let mid = at_along(line, &cum, cum.last().unwrap() / 2.0);
    let parks = !g.edge_area.is_empty();
    let mut best: Option<(f64, [f64; 2])> = None;
    for e in snapper.near(g, m, mid, 600.0).iter().map(|s| s.edge) {
        let w = g.way_of(e * 2);
        if !w.rc().is_path() || (parks && g.area(e as usize) & graph::AREA_PARK == 0) || g.edge_len[e as usize] < 30.0 {
            continue;
        }
        let pts = g.de_points(e * 2);
        let p = at_along(&pts, &cumulative(&pts), f64::from(g.edge_len[e as usize]) / 2.0);
        let off = line.iter().map(|&q| haversine(p, q)).fold(f64::INFINITY, f64::min);
        let d = haversine(p, mid);
        if off > 60.0 && (150.0..=600.0).contains(&d) && best.is_none_or(|b| d < b.0) {
            best = Some((d, p));
        }
    }
    best.map(|b| b.1)
}

/// The matched runs' pieces beside the input line, for one case.
fn debug(g: &Graph, snapper: &Snapper, m: &Metric, coords: &[Vec<f64>], truth: &Value) {
    let line: Vec<[f64; 2]> = coords.iter().map(|p| [p[0], p[1]]).collect();
    for (i, p) in line.iter().enumerate() {
        eprintln!("input {i}: {:.6},{:.6}", p[0], p[1]);
    }
    eprintln!("planned infra {}", truth["infra"]);
    eprintln!("planned classes {}", truth["classes"]);
    let matched = sidewinder_core::matching::match_line(
        g,
        m,
        snapper,
        &line,
        &sidewinder_core::search::SearchControl::default(),
        Some(&mut sidewinder_core::search::Search::new(g)),
    )
    .unwrap();
    for run in &matched.runs {
        eprintln!("run {:.3}..{:.3}", run.from, run.to);
        for (k, p) in run.route.pieces.iter().enumerate() {
            let w = g.way_of(p.de);
            eprintln!(
                "  piece {k} de {} first {} len {:.2} {} {:?} infra {} name {:?} start {:.6},{:.6}",
                p.de,
                run.route.piece_first[k],
                p.len,
                w.rc().name(),
                g.way_of(p.de).level,
                sidewinder_core::kinds::INFRA_NAMES[w.infra_for(p.de & 1 == 1) as usize],
                g.name(w.name),
                p.pts[0][0],
                p.pts[0][1]
            );
        }
        for (d, at) in &run.table {
            eprintln!("  table {d:.2} -> {at:.3}");
        }
    }
}

/// The alternative weighed against the HMM (ANNOTATE_CORRIDOR=1): /v1/sketch's
/// approach made strict. One search under the model, from the line's first
/// point to its last, on stretches whose every 10 m lies within 25 m of the
/// line (the first and last stretches excepted), with a small cost for
/// straying within that. All or nothing: no unmatched spans.
fn corridor(g: &Graph, m: &Metric, snapper: &Snapper, crossings: &sidewinder_core::crossings::Index, line: &[[f64; 2]]) -> Option<(Value, usize)> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    let kx = line[0][1].to_radians().cos() * 111_320.0;
    let origin = line[0];
    let xy = |p: [f64; 2]| ((p[0] - origin[0]) * kx, (p[1] - origin[1]) * 110_540.0);
    let pts: Vec<(f64, f64)> = line.iter().map(|&p| xy(p)).collect();
    let cell = 50.0;
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (i, s) in pts.windows(2).enumerate() {
        let (x0, x1) = (s[0].0.min(s[1].0) - 25.0, s[0].0.max(s[1].0) + 25.0);
        let (y0, y1) = (s[0].1.min(s[1].1) - 25.0, s[0].1.max(s[1].1) + 25.0);
        for cx in (x0 / cell).floor() as i64..=(x1 / cell).floor() as i64 {
            for cy in (y0 / cell).floor() as i64..=(y1 / cell).floor() as i64 {
                grid.entry((cx, cy)).or_default().push(i);
            }
        }
    }
    let offset = |x: f64, y: f64| {
        grid.get(&((x / cell).floor() as i64, (y / cell).floor() as i64)).map_or(f64::INFINITY, |segs| {
            segs.iter()
                .map(|&i| {
                    let (a, b) = (pts[i], pts[i + 1]);
                    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
                    let l2 = vx * vx + vy * vy;
                    let f = if l2 > 0.0 {
                        (((x - a.0) * vx + (y - a.1) * vy) / l2).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    (x - a.0 - f * vx).hypot(y - a.1 - f * vy)
                })
                .fold(f64::INFINITY, f64::min)
        })
    };
    let start = snapper.snap(g, m, line[0], 25.0)?;
    let end = snapper.snap(g, m, *line.last().unwrap(), 25.0)?;
    let cache = RefCell::new(HashMap::<u32, f32>::new());
    let extra = |de: u32| {
        let e = de >> 1;
        if let Some(&c) = cache.borrow().get(&e) {
            return c;
        }
        let geo: Vec<[f64; 2]> = g.de_points(e * 2);
        let mut worst: f64 = 0.0;
        let mut sum = 0.0;
        let mut n: f64 = 0.0;
        for w in geo.windows(2) {
            let steps = (haversine(w[0], w[1]) / 10.0).ceil().max(1.0) as usize;
            for k in 0..=steps {
                let p = sidewinder_core::geo::interpolate(w[0], w[1], k as f64 / steps as f64);
                let (x, y) = xy(p);
                let d = offset(x, y);
                worst = worst.max(d);
                sum += d.min(50.0);
                n += 1.0;
            }
        }
        let c = if worst > 25.0 && e != start.edge && e != end.edge {
            f32::INFINITY
        } else {
            (m.weight(de).min(m.weight(de ^ 1)) * 4.0 * ((sum / n.max(1.0)) / 25.0).powi(2) as f32).max(0.0)
        };
        cache.borrow_mut().insert(e, c);
        c
    };
    let mut search = sidewinder_core::search::Search::new(g);
    let found = search.route_corridor(g, m, &start, &end, extra);
    if found.is_none() && std::env::var("ANNOTATE_CORRIDOR").is_ok_and(|v| v == "debug") {
        let open = cache.borrow().values().filter(|c| c.is_finite()).count();
        eprintln!(
            "corridor failed: start edge {} end edge {} settled {} gave up {} stopped {:?}; {} stretches costed, {} open",
            start.edge,
            end.edge,
            search.settled,
            search.gave_up,
            search.stopped,
            cache.borrow().len(),
            open
        );
    }
    let found = found?;
    let settled = found.settled;
    let route = sidewinder_core::route::assemble(g, m, &found, &start, &end);
    Some((sidewinder_server::shape(g, m, std::slice::from_ref(&route), crossings), settled))
}

fn pct(xs: &mut [f64], q: f64) -> f64 {
    if xs.is_empty() {
        return f64::NAN;
    }
    xs.sort_by(f64::total_cmp);
    xs[((xs.len() - 1) as f64 * q).round() as usize]
}

/// The calm built-in for a mode, in 1.0.0's names: Safer by bike, Chill on foot.
fn calm(mode: &str) -> &'static str {
    if mode == "walk" { "chill" } else { "safer" }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let (path, label) = (&args[1], &args[2]);
    let centre = [args[3].parse::<f64>()?, args[4].parse::<f64>()?];
    let random: usize = args[5].parse()?;
    let g: &'static Graph = Box::leak(Box::new(graph::load(Path::new(path))?));
    let app = Arc::new(App::new(g).with_workers(1));
    app.warm();
    let snapper = Snapper::new(g);
    let mut trips: Vec<(String, Vec<[f64; 2]>)> = Vec::new();
    for file in &args[6..] {
        let all: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(file)?)?;
        for (name, pts) in all {
            trips.push((name, serde_json::from_value(pts)?));
        }
    }
    let mut rng = Rng(0x5eed_0083);
    for k in 0..random {
        let start = sidewinder_core::loops::destination(centre, 6000.0 * rng.next().sqrt(), rng.next() * std::f64::consts::TAU);
        let end = sidewinder_core::loops::destination(start, 1500.0 + 4500.0 * rng.next(), rng.next() * std::f64::consts::TAU);
        trips.push((format!("random {k}"), vec![start, end]));
    }
    // ANNOTATE_LONG="lng,lat,lng,lat": one long trip's cost, its own line and
    // as a GPX track of 10,000 points (exact, and with 5 m of GPS-like error).
    if let Ok(spec) = std::env::var("ANNOTATE_LONG") {
        let v: Vec<f64> = spec.split(',').map(|x| x.parse().unwrap()).collect();
        for mode in ["bike", "walk"] {
            let body: RouteBody = sidewinder_server::street::read(json!({"waypoints": [[v[0], v[1]], [v[2], v[3]]], "mode": mode, "profile": calm(mode)}))?;
            let planned = app.route(&body).map_err(|e| anyhow::anyhow!("route: {}", e.message))?;
            let line = line_of(&planned);
            let length = *cumulative(&line).last().unwrap();
            let gpx = resample(&line, length / 9_999.0);
            let noisy_gpx = {
                let mut pts = noisy(&line, 5.0, &mut rng);
                let step = pts.len().div_ceil(10_000);
                pts = pts.into_iter().step_by(step.max(1)).collect();
                pts
            };
            for (case, pts) in [("route", line.clone()), ("gpx", gpx), ("gpx-noise5", noisy_gpx)] {
                let request = json!({"line": pts, "mode": mode, "profile": calm(mode)});
                let mut times = Vec::new();
                let mut last = Value::Null;
                for _ in 0..5 {
                    let (status, answer, ms) = post(&app, "/v1/annotate", &request).await?;
                    anyhow::ensure!(status == 200, "annotate failed: {answer}");
                    times.push(ms);
                    last = answer;
                }
                eprintln!(
                    "{label} long {mode} {case}: {:.1} km, {} points, matched {}, {} unmatched spans, {} crossings, settled {}, ms p50 {:.0} (runs {:?})",
                    length / 1000.0,
                    pts.len(),
                    last["matched"],
                    last["unmatched"].as_array().map_or(0, Vec::len),
                    last["crossings"].as_array().map_or(0, Vec::len),
                    last["meta"]["work"],
                    pct(&mut times.clone(), 0.5),
                    times.iter().map(|t| t.round() as i64).collect::<Vec<_>>()
                );
            }
        }
        return Ok(());
    }
    // ANNOTATE_ANSWERS=file: route answers from elsewhere (another map's
    // build, say), {"<key>": {"profile": ..., "answer": {...}}}, annotated
    // here and scored against their own crossings and infra.
    if let Ok(file) = std::env::var("ANNOTATE_ANSWERS") {
        let all: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(file)?)?;
        let (mut planned, mut found, mut hit, mut same_x, mut same_i, mut full, mut n) = (0, 0, 0, 0, 0, 0, 0);
        for (name, entry) in &all {
            let truth = &entry["answer"];
            let mode = entry["mode"].as_str().unwrap_or("bike");
            let request = json!({"line": truth["geometry"]["coordinates"], "mode": mode, "profile": calm(mode)});
            let (status, answer, ms) = post(&app, "/v1/annotate", &request).await?;
            if status != 200 {
                eprintln!("{name}: {status} {answer}");
                continue;
            }
            n += 1;
            let line: Vec<[f64; 2]> = line_of(truth);
            let (np, nf, h, _, odd) = score(&crossings(truth), &crossings(&answer));
            (planned, found, hit) = (planned + np, found + nf, hit + h);
            same_x += usize::from(answer["crossings"] == truth["crossings"]);
            same_i += usize::from(spans(&answer, &line) == spans(truth, &line));
            full += usize::from(answer["unmatched"].as_array().is_some_and(Vec::is_empty));
            println!(
                "{}",
                json!({"trip": name, "matched": answer["matched"], "unmatched": answer["unmatched"], "ms": ms, "odd": odd})
            );
        }
        eprintln!(
            "{label} answers: {n} lines, {full} wholly matched | crossings planned {planned} found {found} recall {:.3} precision {:.3} | same crossings {same_x}, same infra (non-empty spans) {same_i}",
            hit as f64 / planned.max(1) as f64,
            hit as f64 / found.max(1) as f64
        );
        return Ok(());
    }
    let mut rows: Vec<Value> = Vec::new();
    let compare = std::env::var("ANNOTATE_CORRIDOR").is_ok();
    let index = if compare {
        sidewinder_core::crossings::Index::from_graph(g)
    } else {
        sidewinder_core::crossings::Index::default()
    };
    for mode in ["bike", "walk"] {
        let params = Params::for_request(if mode == "walk" { "foot" } else { mode }, "calm", false, false, "any", false, false)?;
        let m = Metric::lazy(g, params.clone());
        // As the server keeps it: plain bike weights cached, walks worked out as they go.
        let served = if compare && mode == "bike" {
            Metric::cached(g, params)
        } else {
            Metric::lazy(g, params)
        };
        for (name, pts) in &trips {
            let body: RouteBody = sidewinder_server::street::read(json!({"waypoints": pts, "mode": mode, "profile": calm(mode)}))?;
            let Ok(planned) = app.route(&body) else {
                continue;
            };
            let line = line_of(&planned);
            let length = *cumulative(&line).last().unwrap();
            if length < 300.0 {
                continue;
            }
            let mut cases: Vec<(&str, Vec<Vec<f64>>, Value)> = Vec::new();
            let raw: Vec<Vec<f64>> = serde_json::from_value(planned["geometry"]["coordinates"].clone())?;
            cases.push(("roundtrip", raw, planned.clone()));
            // Another profile's route, annotated as Calm: the line, not Calm's
            // own preference, says where it went.
            let other = if mode == "bike" { "direct" } else { "explore" };
            let body: RouteBody = sidewinder_server::street::read(json!({"waypoints": pts, "mode": mode, "profile": other}))?;
            if let Ok(direct) = app.route(&body)
                && direct["geometry"]["coordinates"] != planned["geometry"]["coordinates"]
            {
                let raw: Vec<Vec<f64>> = serde_json::from_value(direct["geometry"]["coordinates"].clone())?;
                cases.push(("othervibe", raw, direct));
            }
            for rms in [5.0, 10.0, 15.0] {
                let name = match rms as u32 {
                    5 => "noise5",
                    10 => "noise10",
                    _ => "noise15",
                };
                cases.push((name, noisy(&line, rms, &mut rng).iter().map(|p| p.to_vec()).collect(), planned.clone()));
            }
            cases.push(("thin50", resample(&line, 50.0).iter().map(|p| p.to_vec()).collect(), planned.clone()));
            // ANNOTATE_THIN=1: more spacings, for how sparse a line can be.
            if std::env::var("ANNOTATE_THIN").is_ok() {
                for (case, step) in [("thin10", 10.0), ("thin25", 25.0), ("thin100", 100.0), ("thin200", 200.0), ("thin400", 400.0)] {
                    cases.push((case, resample(&line, step).iter().map(|p| p.to_vec()).collect(), planned.clone()));
                }
            }
            // The same line as 300 evenly spaced points, as a GPX export might give it.
            cases.push(("pts300", resample(&line, length / 299.0).iter().map(|p| p.to_vec()).collect(), planned.clone()));
            if let Some(via) = path_near(g, &snapper, &m, &line) {
                let body: RouteBody =
                    sidewinder_server::street::read(json!({"waypoints": [pts[0], via, pts[pts.len() - 1]], "mode": mode, "profile": calm(mode)}))?;
                if let Ok(detour) = app.route(&body) {
                    let raw: Vec<Vec<f64>> = serde_json::from_value(detour["geometry"]["coordinates"].clone())?;
                    cases.push(("detour", raw, detour));
                }
            }
            let (moved_line, (a, b)) = off_network(&line, 80.0);
            if length > 600.0 {
                cases.push(("offnet", moved_line.iter().map(|p| p.to_vec()).collect(), planned.clone()));
            }
            for (case, coords, truth) in cases {
                if std::env::var("ANNOTATE_DEBUG").is_ok_and(|d| d == format!("{name}|{mode}|{case}")) {
                    debug(g, &snapper, &m, &coords, &truth);
                }
                let request = json!({"line": coords, "mode": mode, "profile": calm(mode)});
                let (status, answer, ms) = post(&app, "/v1/annotate", &request).await?;
                if status != 200 {
                    rows.push(json!({"map": label, "trip": name, "mode": mode, "case": case, "status": status, "answer": answer}));
                    continue;
                }
                let line_in: Vec<[f64; 2]> = coords.iter().map(|p| [p[0], p[1]]).collect();
                let diag = sidewinder_core::matching::match_line(
                    g,
                    &m,
                    &snapper,
                    &line_in,
                    &sidewinder_core::search::SearchControl::default(),
                    Some(&mut sidewinder_core::search::Search::new(g)),
                );
                let (sigma, refined, runs) = diag.map_or((f64::NAN, 0, 0), |x| (x.sigma, x.refined, x.runs.len()));
                let mut planned_x = crossings(&truth);
                let mut found_x = crossings(&answer);
                let mut extra = json!({});
                if case == "offnet" {
                    // Score the undisturbed line only, and how much of the
                    // moved span with no street within 25 m went unmatched.
                    let outside = |c: &Crossing| {
                        let cum = cumulative(&line);
                        let along = (0..line.len())
                            .min_by(|&i, &j| haversine(line[i], c.coord).total_cmp(&haversine(line[j], c.coord)))
                            .map(|i| cum[i])
                            .unwrap_or(0.0);
                        along < a - 50.0 || along > b + 50.0
                    };
                    planned_x.retain(outside);
                    found_x.retain(outside);
                    let spans: Vec<[usize; 2]> = serde_json::from_value(answer["unmatched"].clone())?;
                    let unmatched = |i: usize| spans.iter().any(|s| s[0] <= i && i <= s[1]);
                    let cum = cumulative(&line_in);
                    let (mut off, mut off_caught, mut on, mut on_lost) = (0, 0, 0, 0);
                    for (i, &p) in line_in.iter().enumerate() {
                        let inside = cum[i] >= a + 20.0 && cum[i] <= b - 20.0;
                        if inside && snapper.near(g, &m, p, 25.0).is_empty() {
                            off += 1;
                            off_caught += usize::from(unmatched(i));
                        } else if cum[i] < a - 30.0 || cum[i] > b + 30.0 {
                            on += 1;
                            on_lost += usize::from(unmatched(i));
                        }
                    }
                    extra = json!({"offPoints": off, "offUnmatched": off_caught, "onPoints": on, "onUnmatched": on_lost});
                }
                let (np, nf, hit, lit, odd) = score(&planned_x, &found_x);
                let identical = case == "roundtrip" || case == "detour" || case == "othervibe";
                let same_crossings = identical && answer["crossings"] == truth["crossings"];
                let same_infra = identical && answer["infra"] == truth["infra"];
                let same_spans = identical && spans(&answer, &line_in) == spans(&truth, &line_in);
                let mut row = json!({
                    "map": label, "trip": name, "mode": mode, "case": case, "status": status,
                    "points": coords.len(), "metres": length.round(), "ms": (ms * 100.0).round() / 100.0,
                    "settled": answer["meta"]["work"], "matched": answer["matched"], "unmatched": answer["unmatched"],
                    "planned": np, "found": nf, "hit": hit, "lit": lit, "odd": odd, "sigma": sigma, "refined": refined, "runs": runs,
                });
                if identical {
                    row["sameCrossings"] = json!(same_crossings);
                    row["sameInfra"] = json!(same_infra);
                    row["sameSpans"] = json!(same_spans);
                    if !same_crossings {
                        row["crossingsPlanned"] = truth["crossings"].clone();
                        row["crossingsFound"] = answer["crossings"].clone();
                    }
                    if !same_infra {
                        row["infraPlanned"] = truth["infra"].clone();
                        row["infraFound"] = answer["infra"].clone();
                    }
                }
                if let Value::Object(o) = extra {
                    for (k, v) in o {
                        row[k] = v;
                    }
                }
                if compare {
                    let started = Instant::now();
                    let fit = corridor(g, &served, &snapper, &index, &line_in);
                    row["corridorMs"] = json!((started.elapsed().as_secs_f64() * 100_000.0).round() / 100.0);
                    row["corridorFound"] = json!(fit.is_some());
                    if let Some((v, settled)) = fit {
                        let (_, nf, hit, _, _) = score(&crossings(&truth), &crossings(&v));
                        row["corridorSettled"] = json!(settled);
                        row["corridorFoundX"] = json!(nf);
                        row["corridorHit"] = json!(hit);
                        if identical {
                            row["corridorSame"] = json!(v["crossings"] == truth["crossings"] && v["infra"] == truth["infra"]);
                        }
                    }
                }
                rows.push(row);
            }
        }
    }
    for row in &rows {
        println!("{row}");
    }
    // The summary, by mode and case.
    for mode in ["bike", "walk"] {
        for case in [
            "roundtrip",
            "othervibe",
            "noise5",
            "noise10",
            "noise15",
            "thin10",
            "thin25",
            "thin50",
            "thin100",
            "thin200",
            "thin400",
            "pts300",
            "detour",
            "offnet",
        ] {
            let set: Vec<&Value> = rows.iter().filter(|r| r["profile"] == mode && r["case"] == case).collect();
            if set.is_empty() {
                continue;
            }
            let ok: Vec<&&Value> = set.iter().filter(|r| r["status"] == 200).collect();
            let sum = |k: &str| ok.iter().map(|r| r[k].as_f64().unwrap_or(0.0)).sum::<f64>();
            let mut ms: Vec<f64> = ok.iter().map(|r| r["ms"].as_f64().unwrap()).collect();
            let mut matched: Vec<f64> = ok.iter().map(|r| r["matched"].as_f64().unwrap()).collect();
            let mut sigma: Vec<f64> = ok.iter().map(|r| r["sigma"].as_f64().unwrap_or(f64::NAN)).collect();
            let mean_matched = matched.iter().sum::<f64>() / matched.len().max(1) as f64;
            let same = |k: &str| ok.iter().filter(|r| r[k] == true).count();
            eprintln!(
                "{label} {mode:4} {case:9} n={:3} ok={:3} sigma p50 {:.1} matched mean {:.4} min {:.3} | crossings planned {:4} found {:4} recall {:.3} precision {:.3} light {:.3} | same crossings {} infra {} (non-empty spans {}) | ms p50 {:.1} p95 {:.1} | {}",
                set.len(),
                ok.len(),
                pct(&mut sigma, 0.5),
                mean_matched,
                pct(&mut matched, 0.0),
                sum("planned"),
                sum("found"),
                sum("hit") / sum("planned").max(1.0),
                sum("hit") / sum("found").max(1.0),
                sum("lit") / sum("hit").max(1.0),
                same("sameCrossings"),
                same("sameInfra"),
                same("sameSpans"),
                pct(&mut ms, 0.5),
                pct(&mut ms, 0.95),
                if case == "offnet" {
                    format!(
                        "off-network points unmatched {}/{}, on-route points unmatched {}/{}",
                        sum("offUnmatched"),
                        sum("offPoints"),
                        sum("onUnmatched"),
                        sum("onPoints")
                    )
                } else {
                    String::new()
                }
            );
            if compare {
                let found: Vec<&&&Value> = ok.iter().filter(|r| r["corridorFound"] == true).collect();
                let planned_all = sum("planned");
                let hit: f64 = found.iter().map(|r| r["corridorHit"].as_f64().unwrap_or(0.0)).sum();
                let found_x: f64 = found.iter().map(|r| r["corridorFoundX"].as_f64().unwrap_or(0.0)).sum();
                let mut cms: Vec<f64> = ok.iter().filter_map(|r| r["corridorMs"].as_f64()).collect();
                eprintln!(
                    "{label} {mode:4} {case:9} corridor: fitted {}/{} | crossings recall {:.3} precision {:.3} | same {} | ms p50 {:.1} p95 {:.1}",
                    found.len(),
                    ok.len(),
                    hit / planned_all.max(1.0),
                    hit / found_x.max(1.0),
                    ok.iter().filter(|r| r["corridorSame"] == true).count(),
                    pct(&mut cms, 0.5),
                    pct(&mut cms, 0.95),
                );
            }
        }
    }
    Ok(())
}
