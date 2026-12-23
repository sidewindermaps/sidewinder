//! `sidewinder annotate`: match a GPX track onto a graph and report distance,
//! duration, busyness, bike infrastructure, and crossings.

use crate::gpx;
use anyhow::{Context, Result, bail};
use serde_json::json;
use sidewinder_core::cost;
use sidewinder_core::crossings::Index as CrossingIndex;
use sidewinder_core::geo::haversine;
use sidewinder_core::graph;
use sidewinder_core::matching;
use sidewinder_core::search::{Search, SearchControl};
use sidewinder_core::snap;
use sidewinder_server::{Leg, shape_legs};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to match against.
    #[arg(long)]
    graph: PathBuf,
    /// Input GPX file containing `<trkpt>` or `<rtept>` coordinates.
    #[arg(long)]
    gpx: PathBuf,
    /// Travel mode: bike or walk (foot works too).
    #[arg(long, default_value = "bike")]
    mode: String,
    /// Built-in profile for the mode (defaults to safer for bike, chill for walk).
    #[arg(long)]
    profile: Option<String>,
    /// Emit machine-readable JSON instead of the text summary.
    #[arg(long)]
    json: bool,
}

pub fn run(args: Args) -> Result<()> {
    let mode = match args.mode.as_str() {
        "foot" => "walk",
        other => other,
    };
    let model_name = match mode {
        "bike" => match args.profile.as_deref() {
            None | Some("safer") | Some("calm") => "safer",
            Some("direct") => "direct",
            Some("explore") | Some("wander") => "explore",
            Some("scofflaw") | Some("alleycat") => "scofflaw",
            Some(other) => bail!("There's no profile called {other} for bikes."),
        },
        "walk" => match args.profile.as_deref() {
            None | Some("chill") => "walk-chill",
            Some("calm") => "walk-local",
            Some("direct") => "walk-direct",
            Some("explore") | Some("wander") => "walk-explore",
            Some(other) => bail!("There's no profile called {other} for walks."),
        },
        other => bail!("annotate supports mode bike or walk, not {other}."),
    };

    let xml = std::fs::read_to_string(&args.gpx).with_context(|| format!("read GPX {}", args.gpx.display()))?;
    let points = gpx::parse_gpx(&xml).with_context(|| format!("parse GPX {}", args.gpx.display()))?;
    let input_len: f64 = points.windows(2).map(|w| haversine(w[0], w[1])).sum();
    if input_len < 1.0 {
        bail!("GPX track needs to be at least a metre long.");
    }

    let g = graph::load(&args.graph)?;
    let p = cost::Params::builtin(model_name, None)?;
    let m = cost::Metric::new(&g, p);
    let snapper = snap::Snapper::new(&g);
    let crossings_idx = CrossingIndex::from_graph(&g);
    let mut search = Search::new(&g);
    let matched = matching::match_line(&g, &m, &snapper, &points, &SearchControl::request(), Some(&mut search))
        .map_err(|_| anyhow::anyhow!("matching stopped before finishing"))?;

    let mut groups: Vec<&[matching::Run]> = Vec::new();
    let mut first = 0;
    for i in 1..=matched.runs.len() {
        if i == matched.runs.len() || !matched.runs[i].joined {
            groups.push(&matched.runs[first..i]);
            first = i;
        }
    }

    let mut total_dist = 0.0f64;
    let mut total_time = 0.0f64;
    let mut total_ascent = 0.0f64;
    let mut total_descent = 0.0f64;
    let mut busyness_m: BTreeMap<String, f64> = BTreeMap::new();
    let mut infra_m: BTreeMap<String, f64> = BTreeMap::new();
    let mut crossing_count = 0usize;
    let mut all_infra = Vec::new();
    let mut all_crossings = Vec::new();

    for group in groups.into_iter().filter(|gr| !gr.is_empty()) {
        for run in group {
            total_dist += run.route.distance;
            total_time += run.route.time;
            total_ascent += run.route.ascent;
            total_descent += run.route.descent;
        }
        let legs: Vec<Leg> = group
            .iter()
            .map(|run| Leg {
                g: &g,
                m: &m,
                crossings: &crossings_idx,
                route: &run.route,
            })
            .collect();
        let shaped = shape_legs(&m.p, &legs);
        let coords: Vec<[f64; 2]> = shaped["geometry"]["coordinates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| Some([c[0].as_f64()?, c[1].as_f64()?]))
            .collect();
        let mut cum = vec![0.0f64; coords.len()];
        for i in 1..coords.len() {
            cum[i] = cum[i - 1] + haversine(coords[i - 1], coords[i]);
        }
        for span in shaped["classes"].as_array().into_iter().flatten() {
            let (Some(a), Some(b), Some(traffic)) = (span[0].as_u64(), span[1].as_u64(), span[3].as_str()) else {
                continue;
            };
            let (a, b) = (a as usize, b as usize);
            if b < cum.len() && b > a {
                *busyness_m.entry(traffic.to_string()).or_insert(0.0) += cum[b] - cum[a];
            }
        }
        for span in shaped["infra"].as_array().into_iter().flatten() {
            let (Some(a), Some(b), Some(kind)) = (span[0].as_u64(), span[1].as_u64(), span[2].as_str()) else {
                continue;
            };
            let (a, b) = (a as usize, b as usize);
            if b < cum.len() && b > a {
                *infra_m.entry(kind.to_string()).or_insert(0.0) += cum[b] - cum[a];
            }
            all_infra.push(span.clone());
        }
        for c in shaped["crossings"].as_array().into_iter().flatten() {
            crossing_count += 1;
            all_crossings.push(c.clone());
        }
    }

    let unmatched = unmatched_spans(&matched.runs.iter().map(|r| (r.from, r.to)).collect::<Vec<_>>(), points.len());
    let matched_m: f64 = matched.runs.iter().map(|r| r.to_m - r.from_m).sum();
    let share = if unmatched.is_empty() {
        1.0
    } else {
        ((matched_m / input_len).clamp(0.0, 1.0) * 1000.0).floor().min(999.0) / 1000.0
    };

    if args.json {
        let busyness_json: serde_json::Map<String, serde_json::Value> = busyness_m.into_iter().map(|(k, v)| (k, json!((v * 10.0).round() / 10.0))).collect();
        let infra_summary: serde_json::Map<String, serde_json::Value> = infra_m.into_iter().map(|(k, v)| (k, json!((v * 10.0).round() / 10.0))).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "mode": mode,
                "profile": model_name,
                "points": points.len(),
                "matched": share,
                "distance": total_dist.round(),
                "duration": total_time.round(),
                "ascent": total_ascent.round(),
                "descent": total_descent.round(),
                "busyness": busyness_json,
                "infraMeters": infra_summary,
                "infra": all_infra,
                "crossings": all_crossings,
                "unmatched": unmatched,
            }))?
        );
        return Ok(());
    }

    let dist_str = if total_dist >= 1000.0 {
        format!("{:.2} km", total_dist / 1000.0)
    } else {
        format!("{total_dist:.0} m")
    };
    println!(
        "{dist_str}, {:.1} min, up {total_ascent:.0} m, down {total_descent:.0} m; {:.1}% matched ({} points, {} crossings, {} unmatched spans)",
        total_time / 60.0,
        share * 100.0,
        points.len(),
        crossing_count,
        unmatched.len()
    );
    if !busyness_m.is_empty() {
        let parts: Vec<String> = busyness_m.iter().map(|(k, v)| format!("{k} {v:.0} m")).collect();
        println!("busyness: {}", parts.join(", "));
    }
    if !infra_m.is_empty() {
        let parts: Vec<String> = infra_m.iter().map(|(k, v)| format!("{k} {v:.0} m")).collect();
        println!("infra: {}", parts.join(", "));
    }
    Ok(())
}

fn unmatched_spans(runs: &[(f64, f64)], n: usize) -> Vec<[usize; 2]> {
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
