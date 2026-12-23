//! `sidewinder annotate`: match a GPX track onto a graph and report distance,
//! duration, busyness, bike infrastructure, and crossings.

use crate::gpx;
use anyhow::{Context, Result, bail};
use serde_json::json;
use sidewinder_core::cost;
use sidewinder_core::crossings::Index as CrossingIndex;
use sidewinder_core::geo::haversine;
use sidewinder_core::graph;
use sidewinder_core::kinds;
use sidewinder_core::matching;
use sidewinder_core::search::{Search, SearchControl};
use sidewinder_core::snap;
use sidewinder_server::{Leg, piece_traffic_label, remap_group, shape_legs_kept, unmatched_spans};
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
    /// Built-in profile for the mode (defaults to safer for bike, chill for walk; blank supported).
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
            Some("blank") => "bike-blank",
            Some(other) => bail!("There's no profile called {other} for bikes."),
        },
        "walk" => match args.profile.as_deref() {
            None | Some("chill") => "walk-chill",
            Some("calm") => "walk-local",
            Some("direct") => "walk-direct",
            Some("explore") | Some("wander") => "walk-explore",
            Some("blank") => "walk-blank",
            Some(other) => bail!("There's no profile called {other} for walks."),
        },
        other => bail!("annotate supports mode bike or walk, not {other}."),
    };

    let xml = std::fs::read_to_string(&args.gpx).with_context(|| format!("read GPX {}", args.gpx.display()))?;
    let segments = gpx::parse_gpx_segments(&xml).with_context(|| format!("parse GPX {}", args.gpx.display()))?;
    let input_len: f64 = segments.iter().flat_map(|seg| seg.windows(2).map(|w| haversine(w[0], w[1]))).sum();
    if input_len < 1.0 {
        bail!("GPX track needs to be at least a metre long.");
    }

    let g = graph::load(&args.graph)?;
    let p = cost::Params::builtin(model_name, None)?;
    let m = cost::Metric::new(&g, p);
    let snapper = snap::Snapper::new(&g);
    let crossings_idx = CrossingIndex::from_graph(&g);
    let mut search = Search::new(&g);

    let mut all_points: Vec<[f64; 2]> = Vec::new();
    let mut all_runs: Vec<matching::Run> = Vec::new();
    let mut unmatched: Vec<[usize; 2]> = Vec::new();
    for seg in &segments {
        let seg_len: f64 = seg.windows(2).map(|w| haversine(w[0], w[1])).sum();
        let offset_idx = all_points.len();
        let offset = offset_idx as f64;
        all_points.extend_from_slice(seg);
        if seg_len < 1.0 {
            if seg.len() >= 2 {
                unmatched.push([offset_idx, offset_idx + seg.len() - 1]);
            }
            continue;
        }
        let matched = matching::match_line(&g, &m, &snapper, seg, &SearchControl::request(), Some(&mut search))
            .map_err(|_| anyhow::anyhow!("matching stopped before finishing"))?;
        // Compute unmatched spans per segment so a break between <trkseg> blocks
        // never creates a phantom unmatched span across the segment boundary.
        let seg_spans: Vec<(f64, f64)> = matched.runs.iter().map(|r| (r.from, r.to)).collect();
        for [a, b] in unmatched_spans(&seg_spans, seg.len()) {
            unmatched.push([offset_idx + a, offset_idx + b]);
        }
        for (idx, mut run) in matched.runs.into_iter().enumerate() {
            if idx == 0 {
                // Never join consecutive matches across separate GPX `<trkseg>` / `<rte>` segments.
                run.joined = false;
            }
            run.from += offset;
            run.to += offset;
            for entry in &mut run.table {
                entry.1 += offset;
            }
            all_runs.push(run);
        }
    }

    let mut groups: Vec<&[matching::Run]> = Vec::new();
    let mut first = 0;
    for i in 1..=all_runs.len() {
        if i == all_runs.len() || !all_runs[i].joined {
            groups.push(&all_runs[first..i]);
            first = i;
        }
    }

    let mut total_dist = 0.0f64;
    let mut total_time = 0.0f64;
    let mut total_ascent = 0.0f64;
    let mut total_descent = 0.0f64;
    let mut busyness_m: BTreeMap<String, f64> = BTreeMap::new();
    let mut infra_m: BTreeMap<String, f64> = BTreeMap::new();
    let mut all_infra = Vec::new();
    let mut all_crossings = Vec::new();

    for group in groups.into_iter().filter(|gr| !gr.is_empty()) {
        for run in group {
            total_dist += run.route.distance;
            total_time += run.route.time;
            total_ascent += run.route.ascent;
            total_descent += run.route.descent;
            for piece in &run.route.pieces {
                let traffic = piece_traffic_label(&g, &m, piece.de);
                *busyness_m.entry(traffic.to_string()).or_insert(0.0) += piece.len;
                let kind = g.way_hot_of(piece.de).infra_for(piece.de & 1 == 1);
                if kind != kinds::INFRA_NONE {
                    *infra_m.entry(kinds::INFRA_NAMES[kind as usize].to_string()).or_insert(0.0) += piece.len;
                }
            }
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
        let (shaped, kept) = shape_legs_kept(&m.p, &legs, false);
        let (group_infra, group_crossings) = remap_group(group, &shaped, &kept, &all_points);
        all_infra.extend(group_infra);
        all_crossings.extend(group_crossings);
    }
    all_crossings.sort_by_key(|c| c["index"].as_u64());

    let matched_m: f64 = all_runs.iter().map(|r| r.to_m - r.from_m).sum();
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
                "points": all_points.len(),
                "segments": segments.len(),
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
        all_points.len(),
        all_crossings.len(),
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
