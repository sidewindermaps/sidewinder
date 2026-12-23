//! `sidewinder annotate`: match a GPX track onto a graph and report distance,
//! duration, busyness, bike infrastructure, crossings, and opt-in hazard audit
//! and local bypass repair.

use crate::gpx::{self, GpxPoint, GpxWaypoint};
use crate::{PartGuard, unique_part_path};
use anyhow::{Context, Result, bail};
use serde_json::json;
use sidewinder_core::audit::{self, AuditCrossing, AuditOptions, RepairOptions};
use sidewinder_core::cost;
use sidewinder_core::crossings::Index as CrossingIndex;
use sidewinder_core::geo::haversine;
use sidewinder_core::graph;
use sidewinder_core::kinds;
use sidewinder_core::matching;
use sidewinder_core::search::{Search, SearchControl};
use sidewinder_core::snap;
use sidewinder_server::{Leg, audit_crossings_for_group, piece_traffic_label, remap_group, shape_legs_kept_with_levels, unmatched_spans};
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
    /// Audit matched runs for ranked hazard and stress hotspots.
    #[arg(long)]
    audit: bool,
    /// Maximum number of hotspots to emit when auditing (1 to 20).
    #[arg(long, default_value_t = audit::DEFAULT_MAX_HOTSPOTS)]
    max_hotspots: usize,
    /// Suggest calm local bypasses for top repairable hotspots.
    #[arg(long)]
    repair: bool,
    /// Maximum number of repair bypasses to accept (1 to 5).
    #[arg(long, default_value_t = audit::DEFAULT_MAX_FIXES)]
    max_fixes: usize,
    /// Maximum cumulative extra duration in seconds across accepted repairs (0 to 1800).
    #[arg(long, default_value_t = audit::DEFAULT_MAX_EXTRA_DURATION_S)]
    max_extra_duration: f64,
    /// Optional path to write the matched (or repaired, with `--repair`) track as GPX 1.1.
    #[arg(long)]
    gpx_out: Option<PathBuf>,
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
    if !(1..=audit::MAX_HOTSPOTS_CAP).contains(&args.max_hotspots) {
        bail!("--max-hotspots must be between 1 and {}.", audit::MAX_HOTSPOTS_CAP);
    }
    if !(1..=audit::MAX_FIXES_CAP).contains(&args.max_fixes) {
        bail!("--max-fixes must be between 1 and {}.", audit::MAX_FIXES_CAP);
    }
    if !args.max_extra_duration.is_finite() || !(0.0..=audit::MAX_EXTRA_DURATION_CAP_S).contains(&args.max_extra_duration) {
        bail!("--max-extra-duration must be between 0 and {}.", audit::MAX_EXTRA_DURATION_CAP_S);
    }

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
            if !all_runs[first..i].is_empty() {
                groups.push(&all_runs[first..i]);
            }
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
    let need_audit_crossings = args.audit || args.repair;
    let mut audit_crossings: Vec<Vec<AuditCrossing>> = if need_audit_crossings { Vec::with_capacity(groups.len()) } else { Vec::new() };

    for group in &groups {
        for run in *group {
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
        let (shaped, kept, raw_c) = shape_legs_kept_with_levels(&m.p, &legs, false);
        let (group_infra, group_crossings) = remap_group(group, &shaped, &kept, &all_points);
        if need_audit_crossings {
            audit_crossings.push(audit_crossings_for_group(&group_crossings, &raw_c));
        }
        all_infra.extend(group_infra);
        all_crossings.extend(group_crossings);
    }
    all_crossings.sort_by_key(|c| c["index"].as_u64());

    let repair_result = if args.repair {
        let repair_model = if mode == "walk" { "walk-chill" } else { "safer" };
        let repair_m = if model_name == repair_model {
            m.clone()
        } else {
            cost::Metric::new(&g, cost::Params::builtin(repair_model, None)?)
        };
        let max_hotspots = if args.audit { args.max_hotspots } else { audit::MAX_REPAIR_CANDIDATES };
        Some(
            audit::audit_and_repair_groups(
                &g,
                &m,
                &repair_m,
                &crossings_idx,
                &groups,
                &all_points,
                Some(&audit_crossings),
                AuditOptions { max_hotspots },
                RepairOptions {
                    max_fixes: args.max_fixes,
                    max_extra_duration: args.max_extra_duration,
                    max_fix_extra_duration: audit::DEFAULT_MAX_FIX_EXTRA_DURATION_S,
                },
                &mut search,
                &SearchControl::request(),
            )
            .map_err(|_| anyhow::anyhow!("repair search stopped before finishing"))?,
        )
    } else {
        None
    };

    let audit_hotspots = if args.audit {
        if let Some(ref res) = repair_result {
            Some(res.hotspots.clone())
        } else {
            Some(audit::audit_groups(
                &g,
                &m,
                &crossings_idx,
                &groups,
                all_points.len(),
                Some(&audit_crossings),
                AuditOptions {
                    max_hotspots: args.max_hotspots,
                },
            ))
        }
    } else {
        None
    };

    if let Some(out_path) = args.gpx_out {
        // Preserve separate `<trkseg>` blocks across GPX segments and unmatched gaps.
        let trk_segs: Vec<Vec<GpxPoint>> = if let Some(ref res) = repair_result {
            res.repaired_groups
                .iter()
                .map(|route| {
                    route
                        .coords
                        .iter()
                        .enumerate()
                        .map(|(i, &[lon, lat])| GpxPoint {
                            lon,
                            lat,
                            ele: route.ele.get(i).copied(),
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|seg| !seg.is_empty())
                .collect()
        } else {
            groups
                .iter()
                .map(|group| {
                    let mut seg = Vec::new();
                    let mut last_pt: Option<[f64; 2]> = None;
                    for run in *group {
                        let skip = usize::from(last_pt.zip(run.route.coords.first()).is_some_and(|(a, &b)| a == b));
                        for (i, &[lon, lat]) in run.route.coords.iter().enumerate().skip(skip) {
                            seg.push(GpxPoint {
                                lon,
                                lat,
                                ele: run.route.ele.get(i).copied(),
                            });
                        }
                        if let Some(&last) = run.route.coords.last() {
                            last_pt = Some(last);
                        }
                    }
                    seg
                })
                .filter(|seg| !seg.is_empty())
                .collect()
        };
        let seg_slices: Vec<&[GpxPoint]> = trk_segs.iter().map(Vec::as_slice).collect();
        let mut waypoints = Vec::new();
        if let Some(first) = trk_segs.first().and_then(|s| s.first()) {
            waypoints.push(GpxWaypoint {
                lon: first.lon,
                lat: first.lat,
                name: Some("Start".into()),
            });
        }
        if let Some(last) = trk_segs.last().and_then(|s| s.last()) {
            waypoints.push(GpxWaypoint {
                lon: last.lon,
                lat: last.lat,
                name: Some("Finish".into()),
            });
        }
        let title = if repair_result.as_ref().is_some_and(|r| !r.repairs.is_empty()) {
            "Sidewinder repaired track"
        } else {
            "Sidewinder matched track"
        };
        let xml = gpx::format_gpx_segments(title, &seg_slices, &waypoints, &[]);
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut part = PartGuard::new(unique_part_path(&out_path, "annotate.gpx"));
        std::fs::write(part.path(), xml)?;
        std::fs::rename(part.path(), &out_path)?;
        part.disarm();
    }

    let matched_m: f64 = all_runs.iter().map(|r| r.to_m - r.from_m).sum();
    let share = if unmatched.is_empty() {
        1.0
    } else {
        ((matched_m / input_len).clamp(0.0, 1.0) * 1000.0).floor().min(999.0) / 1000.0
    };

    if args.json {
        let busyness_json: serde_json::Map<String, serde_json::Value> = busyness_m.into_iter().map(|(k, v)| (k, json!((v * 10.0).round() / 10.0))).collect();
        let infra_summary: serde_json::Map<String, serde_json::Value> = infra_m.into_iter().map(|(k, v)| (k, json!((v * 10.0).round() / 10.0))).collect();
        let mut out = json!({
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
        });
        if let Some(hotspots) = audit_hotspots {
            out["hotspots"] = serde_json::to_value(&hotspots)?;
        }
        if let Some(res) = repair_result {
            let repairs_json: Vec<serde_json::Value> = res
                .repairs
                .iter()
                .map(|r| {
                    json!({
                        "hotspotId": r.hotspot_id,
                        "hotspotKind": r.hotspot_kind,
                        "street": r.street,
                        "replaceSpan": r.replace_span,
                        "originalSummary": r.original_summary,
                        "bypassSummary": r.bypass_summary,
                        "delta": r.delta,
                    })
                })
                .collect();
            out["repairs"] = serde_json::Value::Array(repairs_json);
            out["repairSummary"] = serde_json::to_value(&res.repair_summary)?;
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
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
    if let Some(hotspots) = audit_hotspots {
        println!("hotspots: {}", hotspots.len());
        for h in &hotspots {
            let street = if h.street.is_empty() { "(unnamed)" } else { h.street.as_str() };
            println!(
                "  #{} [{:?}] {:?} {} ({:.0} m, span {}-{}, score {:.1})",
                h.rank, h.severity, h.kind, street, h.distance, h.input_span[0], h.input_span[1], h.score
            );
        }
    }
    if let Some(res) = repair_result {
        println!(
            "repairs: {} fix(es), {:+.0} s, {:+.0} m, {:.0} m busy avoided, {} unsignalized crossings avoided",
            res.repair_summary.fix_count,
            res.repair_summary.total_extra_duration,
            res.repair_summary.total_extra_distance,
            res.repair_summary.busy_meters_avoided,
            res.repair_summary.unsignalized_crossings_avoided
        );
    }
    Ok(())
}
