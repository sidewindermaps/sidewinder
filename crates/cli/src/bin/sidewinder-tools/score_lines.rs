//! `score-lines`: other engines' answers scored by Sidewinder's ruler.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sidewinder_cli::answers::{WalkSides, explain_route, explain_sides, gh_shape};
use sidewinder_core::cost;
use sidewinder_core::geo;
use sidewinder_core::graph;
use sidewinder_core::route;
use sidewinder_core::search;
use sidewinder_core::snap;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    experiment: WalkSides,
    /// Include per-stretch OSM ids, areas, weights and turn costs.
    #[arg(long)]
    explain: bool,
    /// Original trip points for endpoint sides; recorded centrelines lose them.
    #[arg(long)]
    endpoint_trips: Option<PathBuf>,
    #[arg(long)]
    graph: PathBuf,
    /// {trip name: answer with "coords"}
    #[arg(long)]
    answers: PathBuf,
    #[arg(long)]
    out: PathBuf,
    /// How close a stretch must lie to the line, metres.
    #[arg(long = "tolerance-m", alias = "tol", default_value_t = 5.0)]
    tol: f64,
    /// The model the lines are priced and scored under.
    #[arg(long, default_value = "safer")]
    model: String,
    #[arg(long)]
    params: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        experiment,
        explain,
        endpoint_trips,
        graph,
        answers,
        out,
        tol,
        model,
        params,
    } = args;
    let endpoints: Option<serde_json::Map<String, Value>> = endpoint_trips
        .as_ref()
        .map(|path| -> Result<_> { Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?) })
        .transpose()?;
    let g = graph::load(&graph)?;
    let mut m = cost::Metric::new(&g, cost::Params::builtin(&model, params.as_deref())?);
    let facts = experiment.load(&g, &graph, &mut m, explain)?;
    anyhow::ensure!(endpoint_trips.is_none() || m.sided(), "--endpoint-trips requires sides");
    let crossings = if m.p.alleycat {
        sidewinder_core::crossings::Index::new(&g)
    } else {
        sidewinder_core::crossings::Index::default()
    };
    let snapper = snap::Snapper::new(&g);
    let input: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(&answers)?)?;
    let mut results = serde_json::Map::new();
    for (name, ans) in &input {
        let Some(coords) = ans.get("coords") else {
            results.insert(name.clone(), json!({"error": "no answer"}));
            continue;
        };
        let full: Vec<Vec<f64>> = serde_json::from_value(coords.clone())?;
        let pts: Vec<[f64; 2]> = full.iter().map(|c| [c[0], c[1]]).collect();
        let original = endpoints
            .as_ref()
            .map(|all| -> Result<[[f64; 2]; 2]> {
                let pairs: Vec<[f64; 2]> = serde_json::from_value(all.get(name).with_context(|| format!("no endpoint trip for {name}"))?.clone())?;
                anyhow::ensure!(pairs.len() >= 2, "endpoint trip needs two points");
                Ok([pairs[0], pairs[pairs.len() - 1]])
            })
            .transpose()?;
        match corridor_route(&g, &m, &snapper, &pts, tol, original) {
            Ok((r, chosen)) => {
                let mut v = gh_shape(&g, &m, &r, &crossings);
                if explain {
                    v["explanation"] = explain_route(&g, &m, &r);
                }
                if let Some(facts) = &facts {
                    v["explanation"] = explain_sides(&g, &m, &r, facts.as_ref(), chosen.as_deref(), m.p.absent_side_factor, explain);
                }
                // Their own length, and how much of their line the match covers.
                let theirs: f64 = pts.windows(2).map(|w| graph::haversine(w[0], w[1])).sum();
                v["their_distance"] = json!(ans.get("distance").and_then(|d| d.as_f64()).unwrap_or(theirs));
                v["matched_share"] = json!(r.distance / theirs.max(1.0));
                eprintln!("{name:45} theirs {:.2} mi, matched {:.2} mi", theirs / 1609.344, r.distance / 1609.344);
                results.insert(name.clone(), v);
            }
            Err(e) => {
                eprintln!("{name:45} {e}");
                results.insert(name.clone(), json!({"error": e.to_string()}));
            }
        }
    }
    std::fs::write(&out, serde_json::to_string(&Value::Object(results))?)?;

    Ok(())
}

/// Another engine's line, laid onto the graph: the cheapest path under `m`
/// using only stretches whose every point lies within `tol` metres of the line.
#[allow(clippy::too_many_arguments)]
fn corridor_route(
    g: &graph::Graph,
    m: &cost::Metric,
    snapper: &snap::Snapper,
    pts: &[[f64; 2]],
    tol: f64,
    original: Option<[[f64; 2]; 2]>,
) -> Result<(route::Route, Option<Vec<u8>>)> {
    let lat0 = pts.iter().map(|p| p[1]).sum::<f64>() / pts.len() as f64;
    let (kx, ky) = (lat0.to_radians().cos() * 111_320.0, 110_540.0);
    let origin = pts[0][0];
    let proj: Vec<(f64, f64)> = pts.iter().map(|p| (geo::unwrap_longitude(origin, p[0]) * kx, p[1] * ky)).collect();
    // A grid over the line's segments, for the distance test.
    let cell = 50.0;
    let mut grid: std::collections::HashMap<(i64, i64), Vec<usize>> = std::collections::HashMap::new();
    for (i, s) in proj.windows(2).enumerate() {
        let (x0, x1) = (s[0].0.min(s[1].0) - tol, s[0].0.max(s[1].0) + tol);
        let (y0, y1) = (s[0].1.min(s[1].1) - tol, s[0].1.max(s[1].1) + tol);
        for cx in (x0 / cell).floor() as i64..=(x1 / cell).floor() as i64 {
            for cy in (y0 / cell).floor() as i64..=(y1 / cell).floor() as i64 {
                grid.entry((cx, cy)).or_default().push(i);
            }
        }
    }
    let near = |x: f64, y: f64| {
        grid.get(&((x / cell).floor() as i64, (y / cell).floor() as i64)).is_some_and(|segs| {
            segs.iter().any(|&i| {
                let (a, b) = (proj[i], proj[i + 1]);
                let (vx, vy) = (b.0 - a.0, b.1 - a.1);
                let l2 = vx * vx + vy * vy;
                let f = if l2 > 0.0 {
                    (((x - a.0) * vx + (y - a.1) * vy) / l2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ((x - a.0 - f * vx).powi(2) + (y - a.1 - f * vy).powi(2)).sqrt() <= tol
            })
        })
    };
    // Near the two ends a stretch is only partly ridden: there, one point on the line is enough.
    let ends = [proj[0], proj[proj.len() - 1]];
    let near_end = |x: f64, y: f64| ends.iter().any(|e| ((x - e.0).powi(2) + (y - e.1).powi(2)).sqrt() <= 150.0);
    // A recorded car line already chose its endpoints. Match those points,
    // including a partial long edge or motorway, rather than applying the
    // rules for placing a new trip. Keep ordinary rider matching unchanged.
    let car_ends = if m.is_car() {
        Some([pts[0], pts[pts.len() - 1]].map(|p| snapper.near(g, m, p, tol)))
    } else {
        None
    };
    let keep: Vec<bool> = (0..g.n_edges())
        .map(|e| {
            let xy: Vec<(f64, f64)> = g
                .edge_points(e)
                .iter()
                .map(|p| (geo::unwrap_longitude(origin, graph::to_deg(p[0])) * kx, graph::to_deg(p[1]) * ky))
                .collect();
            let on = xy.iter().filter(|p| near(p.0, p.1)).count();
            on == xy.len()
                || (on >= 1 && xy.iter().any(|p| near_end(p.0, p.1)))
                || car_ends.as_ref().is_some_and(|ends| ends.iter().flatten().any(|c| c.edge as usize == e))
        })
        .collect();
    let mut c = cost::Metric::cached(g, m.p.clone()).with_overlay_from(m);
    c.restrict(|e| keep[e]);
    let mut search = search::Search::new(g);
    let matched_end = |index: usize, point| {
        if let Some(ends) = &car_ends {
            ends[index].first().map(|s| snap::snap_at(g, s.edge, s.seg, s.t, f64::from(s.dist_m)))
        } else {
            snapper.snap(g, &c, point, 150.0)
        }
    };
    let mut a = matched_end(0, pts[0]).context("start not on the graph")?;
    let mut b = matched_end(1, pts[pts.len() - 1]).context("finish not on the graph")?;
    if let Some(points) = original {
        a.original = Some(points[0]);
        b.original = Some(points[1]);
    }
    let found = search.route(g, &c, &a, &b).context("the line doesn't follow the graph")?;
    let chosen = m.sided().then(|| found.sides.clone());
    Ok((route::assemble(g, m, &found, &a, &b), chosen))
}
