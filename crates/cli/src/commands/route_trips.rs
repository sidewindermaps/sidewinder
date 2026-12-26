//! `sidewinder route-trips`: route a JSON batch of trips with timing and diagnostics.
use crate::answers::{WalkSides, explain_route, explain_sides, gh_shape};
use crate::maps::rider_rule;
use crate::peak_rss_mb;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::plan::Planner;
use sidewinder_core::route;
use sidewinder_core::snap;
use sidewinder_server as serve;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    experiment: WalkSides,
    /// Include per-stretch OSM ids, areas, weights and turn costs.
    #[arg(long)]
    explain: bool,
    /// Built graph file to route on.
    #[arg(long)]
    graph: PathBuf,
    /// Built-in model name (e.g. `safer`, `direct`, `explore`, `walk-chill`, `car`).
    #[arg(long, default_value = "safer")]
    model: String,
    /// Changes to the model, as JSON: '{"cross_busy": 0}'.
    #[arg(long)]
    params: Option<String>,
    /// Input JSON object mapping trip names to `[[lon, lat], ...]` waypoint arrays.
    #[arg(long)]
    trips: PathBuf,
    /// Output JSON file path for routed results.
    #[arg(long)]
    out: PathBuf,
    /// Route each trip this many times and report the median time.
    #[arg(long, default_value_t = 3)]
    repeat: usize,
    /// Weights kept for every stretch ("cached") or worked out as the search goes ("lazy").
    #[arg(long, default_value = "auto")]
    weights: String,
    /// Custom profile preferences as JSON (e.g. `'{"parks": 1.5}'`).
    #[arg(long, alias = "tune")]
    preferences: Option<String>,
    /// With --preferences: search long legs exactly (weight 1) for comparison.
    #[arg(long)]
    exact: bool,
    /// Use the graph's contraction hierarchy (`<graph>.hier` and weights) as `serve` does.
    #[arg(long)]
    hierarchy: bool,
    /// Optional explicit `.hier` path to load with `--hierarchy` (default: `<graph>.hier`).
    #[arg(long)]
    hier: Option<PathBuf>,
    /// Bypass loaded Turn-Table CCH sidecars and force A* (for A/B benchmarks).
    #[arg(long)]
    no_turn_tables: bool,
    /// Include `crossings` arrays in each answer, matching the HTTP API.
    #[arg(long)]
    crossings: bool,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        experiment,
        explain,
        graph,
        model,
        params,
        trips,
        out,
        repeat,
        weights,
        preferences,
        exact,
        hierarchy,
        hier: hier_override,
        no_turn_tables,
        crossings: list_crossings,
    } = args;
    let mut p = cost::Params::builtin(&model, params.as_deref())?;
    let preferred = preferences
        .as_deref()
        .map(|json| sidewinder_core::preferences::Preferences::parse(sidewinder_core::preferences::Mode::of(&p), json))
        .transpose()?;
    anyhow::ensure!(!exact || preferred.is_some(), "--exact goes with --preferences");
    if exact {
        p.long_leg_weight = 1.0;
        p.tile_leg_weight = 1.0;
    }
    let p = match &preferred {
        Some(t) => {
            eprintln!("preferences {}: {}", t.id(&model), t.echo());
            t.apply(&p, &model).map_err(|e| anyhow::anyhow!(e))?
        }
        None => p,
    };
    let g = graph::load(&graph)?;
    let t0 = Instant::now();
    let mut m = match weights.as_str() {
        "cached" => cost::Metric::cached(&g, p),
        "lazy" => cost::Metric::lazy(&g, p),
        _ => cost::Metric::new(&g, p),
    };
    let facts = experiment.load(&g, &graph, &mut m, explain)?;
    // The hierarchy, as `serve` loads it: refused files are logged.
    let pool = if hierarchy {
        let hier = hier_override.unwrap_or_else(|| sidewinder_core::hierarchy::path_for(&graph));
        anyhow::ensure!(hier.exists(), "no hierarchy at {}: `sidewinder hierarchy --customize` makes it", hier.display());
        let pool = std::sync::Arc::new(sidewinder_core::hierarchy::Pool::load(&hier, &g)?);
        for why in &pool.refused {
            eprintln!("{why}; left out");
        }
        let which = pool.which(&g, &m.p);
        match which {
            Some((name, lambda, per_m)) => eprintln!("hierarchy: {name}'s weights divided by {lambda:.3}, plus {per_m:.4} a metre"),
            None => eprintln!("hierarchy: no profile here bounds this model"),
        }
        let potential = pool.potential_for(&g, &m.p);
        if let Some((_, share)) = potential.as_ref().and_then(|e| e.blend.as_ref()) {
            eprintln!("hierarchy: blended with another profile's weights times {share:.4}");
        } else if let Some([c0, c1]) = potential.as_ref().and_then(|e| e.potentials.mix2_coeffs()) {
            eprintln!("hierarchy: per-arc mix2 weights ({c0:.4}, {c1:.4})");
        }
        m = m.with_potential(potential);
        if !no_turn_tables {
            let tt = pool.turn_table_for(&g, &m.p);
            let cert_tt = if tt.is_none() { pool.certifying_turn_table_for(&g, &m.p) } else { None };
            if tt.is_some() {
                eprintln!("hierarchy: turn-table CCH active ({} loaded)", pool.turn_tables.len());
            } else if cert_tt.is_some() {
                eprintln!("hierarchy: certifying turn-table CCH active ({} loaded)", pool.turn_tables.len());
            }
            m = m.with_turn_table(tt).with_certifying_turn_table(cert_tt);
        }
        if m.potential.is_none() && m.turn_table.is_none() && m.certifying_turn_table.is_none() {
            eprintln!("estimate: the straight line");
        }
        Some(pool)
    } else {
        None
    };
    let t_metric = t0.elapsed();
    let crossings = if m.p.alleycat || list_crossings {
        sidewinder_core::crossings::Index::new(&g)
    } else {
        sidewinder_core::crossings::Index::default()
    };
    let snapper = snap::Snapper::new(&g);
    let marks = sidewinder_core::rider_ends::Marks {
        hierarchy: pool.as_ref().and_then(|p| p.rider_ends()),
    };
    let rider_ends = rider_rule(&g, &graph, marks);
    let trips: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(&trips)?)?;
    let mut results = serde_json::Map::new();
    let mut held = 0usize;
    for (name, pts) in &trips {
        let pts: Vec<[f64; 2]> = serde_json::from_value(pts.clone())?;
        let mut p = Planner::new(&g, &m, &snapper).with_rider_ends(rider_ends).with_hierarchy(pool.clone());
        p.search.disable_turn_tables = no_turn_tables;
        // As `serve` budgets a map with a hierarchy: a long leg with no close
        // estimate may settle 16 M.
        if hierarchy
            && !m.is_car()
            && m.potential.as_ref().is_none_or(|e| e.looseness() > serve::profiles::POTENTIAL_LAMBDA_MAX)
            && graph::haversine(pts[0], pts[pts.len() - 1]) >= f64::from(m.p.long_leg_m)
        {
            p.search.control.max_settled = p.search.control.max_settled.max(serve::profiles::PREPARING_SETTLED);
        }
        let mut times = Vec::new();
        let mut answer = Value::Null;
        for _ in 0..repeat.max(1) {
            let t = Instant::now();
            let result = if preferred.is_some() {
                plan_tuned(&mut p, pts[0], pts[pts.len() - 1], exact)
            } else {
                p.plan_capped(pts[0], pts[pts.len() - 1])
            };
            match result {
                Ok(r) => {
                    times.push(t.elapsed().as_secs_f64() * 1000.0);
                    // A leg's own view, when private streets were open to it.
                    let lm = p.leg.as_ref().unwrap_or(&m);
                    answer = gh_shape(&g, lm, &r, &crossings);
                    if list_crossings && answer.get("crossings").is_none() {
                        answer["crossings"] = serve::shape(&g, lm, std::slice::from_ref(&r), &crossings)["crossings"].take();
                    }
                    if let Some(facts) = &facts {
                        answer["explanation"] = explain_sides(
                            &g,
                            lm,
                            &r,
                            facts.as_ref(),
                            m.sided().then_some(r.sides.as_slice()),
                            m.p.absent_side_factor,
                            explain,
                        );
                    } else if explain {
                        answer["explanation"] = explain_route(&g, lm, &r);
                    }
                }
                Err(e) => {
                    times.push(t.elapsed().as_secs_f64() * 1000.0);
                    answer = json!({"error": e.to_string()});
                    break;
                }
            }
        }
        answer["search_bytes"] = json!(p.search.bytes());
        answer["directory_bytes"] = json!(p.search.directory_bytes());
        answer["last_search_settled"] = json!(p.search.settled);
        answer["last_search_exhausted"] = json!(p.search.gave_up);
        times.sort_by(f64::total_cmp);
        if let Some(obj) = answer.as_object_mut()
            && !times.is_empty()
        {
            obj.insert("ms".into(), json!(times[times.len() / 2]));
        }
        eprintln!(
            "{name:45} {}",
            answer.get("distance").map_or("error".to_string(), |d| format!(
                "{:.2} km  {:.1} ms",
                d.as_f64().unwrap_or(0.0) / 1000.0,
                times.get(times.len() / 2).copied().unwrap_or(0.0)
            ))
        );
        held = held.max(p.search.bytes());
        results.insert(name.clone(), answer);
    }
    std::fs::write(&out, serde_json::to_string(&Value::Object(results))?)?;
    eprintln!(
        "metric {:.1?} ({}); search state held {:.1} MB; peak memory {:.0} MB",
        t_metric,
        if m.is_cached() { "cached" } else { "lazy" },
        held as f64 / 1e6,
        peak_rss_mb()
    );

    Ok(())
}

/// A custom profile's leg under its detour cap, as the server would plan it:
/// retries under the same rules keep the hierarchy's potential, and Direct's
/// reference search gets Direct's own from the planner's hierarchy.
fn plan_tuned(p: &mut Planner, a: [f64; 2], b: [f64; 2], exact: bool) -> Result<route::Route> {
    let (g, m) = (p.g, p.m);
    let pool = p.hierarchy.clone();
    let not_near = "One of those points isn't near a street or path. Try moving it.";
    let sa = p.snapper.snap(g, m, a, sidewinder_core::plan::SNAP_M).context(not_near)?;
    let sb = p.snapper.snap(g, m, b, sidewinder_core::plan::SNAP_M).context(not_near)?;
    let found = sidewinder_core::plan::capped(&mut p.search, g, m, &sa, &sb, |mut q| {
        let same = q.rules == m.p.rules;
        if exact && !same {
            q.long_leg_weight = 1.0;
            q.tile_leg_weight = 1.0;
        }
        let r = cost::Metric::lazy(g, q).with_overlay_from(m);
        let potential = match &pool {
            Some(pool) => pool.potential_for(g, &r.p),
            None if same => m.potential.clone(),
            None => None,
        };
        let turn_table = pool.as_ref().and_then(|pool| pool.turn_table_for(g, &r.p));
        let cert_turn_table = if turn_table.is_none() {
            pool.as_ref().and_then(|pool| pool.certifying_turn_table_for(g, &r.p))
        } else {
            None
        };
        Box::new(
            r.with_potential(potential)
                .with_turn_table(turn_table)
                .with_certifying_turn_table(cert_turn_table),
        )
    });
    let (route, _) = found.with_context(|| {
        if p.search.gave_up {
            "The search gave up before finding a way: the trip is too far for it."
        } else {
            "There's no way through between those points."
        }
    })?;
    Ok(route)
}
