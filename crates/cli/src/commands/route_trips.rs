//! `sidewinder route-trips`: route a set of trips in the bench's format (the guard's).
use crate::answers::{WalkSides, explain_route, explain_sides, gh_shape};
use crate::maps::rider_rule;
use crate::peak_rss_mb;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::landmarks;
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
    #[arg(long)]
    graph: PathBuf,
    #[arg(long, default_value = "safer")]
    model: String,
    /// Changes to the model, as JSON: '{"cross_busy": 0}'.
    #[arg(long)]
    params: Option<String>,
    #[arg(long)]
    trips: PathBuf,
    #[arg(long)]
    out: PathBuf,
    /// Route each trip this many times and report the median time.
    #[arg(long, default_value_t = 3)]
    repeat: usize,
    /// Weights kept for every stretch ("cached") or worked out as the search goes ("lazy").
    #[arg(long, default_value = "auto")]
    weights: String,
    /// Use the graph's landmarks (`sidewinder landmarks`) where it has them for this model.
    #[arg(long = "landmarks", alias = "alt")]
    alt: bool,
    /// A custom profile's preferences on the model, as JSON
    /// (design notes, section 3): '{"parks": 1.5}'. With --alt, the
    /// landmarks that bound it best, divided by the most it lowers any cost.
    #[arg(long, alias = "tune")]
    preferences: Option<String>,
    /// With --alt: read landmarks from this file, not the graph's own.
    #[arg(long)]
    alt_file: Option<PathBuf>,
    /// With --alt and --preferences: divide the landmark bound by this instead
    /// (experiments: 1 uses a lowering profile's base bound undivided, which
    /// can overestimate).
    #[arg(long)]
    bound_divisor: Option<f32>,
    /// With --preferences: search long legs exactly (weight 1), Direct's
    /// reference under a detour cap too, to compare landmarks on and off.
    #[arg(long)]
    exact: bool,
    /// Use the graph's hierarchy (`<graph>.hier` and its weights, #87)
    /// as the server would: the profile that bounds the model (divided
    /// by λ), in place of landmarks; long legs exact. Without --alt, as
    /// a map without landmarks (#87, 7b): a model none bounds goes on the
    /// straight line, and a long leg with no estimate or one divided by
    /// more than 3 may settle 16 M.
    #[arg(long)]
    hierarchy: bool,
    /// Add each answer's `crossings`, as the server lists them (busy
    /// streets crossed, turned across or joined; their lights and facts).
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
        alt: use_alt,
        preferences,
        alt_file,
        bound_divisor,
        exact,
        hierarchy,
        crossings: list_crossings,
    } = args;
    let mut p = cost::Params::builtin(&model, params.as_deref())?;
    let preferred = preferences
        .as_deref()
        .map(|json| sidewinder_core::preferences::Preferences::parse(p.foot, json))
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
    // The file's sets and tiles, for a custom profile's Direct search under its cap.
    let mut others = (Vec::new(), Vec::new());
    let rider_alt = alt_file.clone().unwrap_or_else(|| landmarks::path_for(&graph));
    if use_alt {
        let file = alt_file.unwrap_or_else(|| landmarks::path_for(&graph));
        let loaded = landmarks::load_all(&file, &g)?;
        let sets = loaded.sets;
        others = (sets.clone(), loaded.tiles.clone());
        if preferred.is_some() {
            // A custom profile: the set that lowers least, tiles first as in search.
            m.tiles = sidewinder_core::preferences::pick_tiles(&loaded.tiles, &m.p);
            m.alt = sidewinder_core::preferences::pick_set(&sets, &m.p);
            if let Some(d) = bound_divisor {
                // Experiments: with a divisor given, another model's
                // set (the file's first) when none matches.
                m.tiles = m.tiles.map(|(c, _)| (c, d));
                m.alt = m.alt.map(|(s, _)| (s, d));
                if m.alt.is_none() && m.tiles.is_none() {
                    m.alt = sets.first().map(|s| (s.clone(), d));
                }
            }
            let said = |d: Option<f32>| d.map_or("none".to_string(), |d| format!("bound divided by {d:.3}"));
            eprintln!(
                "preferences landmarks: tiles {}; continental {}",
                said(m.tiles.as_ref().map(|t| t.1)),
                said(m.alt.as_ref().map(|a| a.1))
            );
        } else {
            m = m.with_tiles(&loaded.tiles);
            m = m.with_landmarks(&sets);
        }
        if let Some((c, _)) = &m.tiles {
            eprintln!("tiles: {} for this model, {:.1} MB", c.tables().len(), c.bytes() as f64 / 1e6);
        }
        // With the hierarchy too, it may still bound the model (below).
        if m.alt.is_none() && m.tiles.is_none() && !hierarchy {
            bail!("no landmarks for this model in {}", file.display());
        }
    }
    let facts = experiment.load(&g, &graph, &mut m, explain)?;
    // The hierarchy (#87), as `serve` loads it: refused files are logged.
    let pool = if hierarchy {
        let hier = sidewinder_core::hierarchy::path_for(&graph);
        anyhow::ensure!(hier.exists(), "no hierarchy at {}: `sidewinder hierarchy --customize` makes it", hier.display());
        let pool = std::sync::Arc::new(sidewinder_core::hierarchy::Pool::load(&hier, &g)?);
        for why in &pool.refused {
            eprintln!("{why}; left out");
        }
        let which = pool.which(&g, &m.p);
        match which {
            Some((name, lambda, per_m)) => eprintln!("hierarchy: {name}'s weights divided by {lambda:.3}, plus {per_m:.4} a metre"),
            // A map without landmarks still serves it (#87, 7b).
            None => eprintln!("hierarchy: no profile here bounds this model"),
        }
        let potential = pool.potential_for(&g, &m.p);
        if let Some((_, share)) = potential.as_ref().and_then(|e| e.blend.as_ref()) {
            // #17: a blend of two profiles' weights.
            eprintln!("hierarchy: blended with another profile's weights times {share:.4}");
        }
        m = m.with_potential(potential);
        if m.potential.is_none() && (m.alt.is_some() || m.tiles.is_some()) && which.is_some_and(|w| w.1 > cost::KEEP_LANDMARKS_ABOVE_LAMBDA) {
            eprintln!(
                "hierarchy: landmarks kept, the divisor over {} (cost::KEEP_LANDMARKS_ABOVE_LAMBDA)",
                cost::KEEP_LANDMARKS_ABOVE_LAMBDA
            );
        }
        // With --alt, as before: landmarks or the hierarchy. Without,
        // a map without landmarks, which serves such a model on the
        // straight line.
        anyhow::ensure!(
            !use_alt || m.potential.is_some() || m.alt.is_some() || m.tiles.is_some(),
            "neither the landmarks nor the hierarchy bound this model"
        );
        if m.potential.is_none() && m.alt.is_none() && m.tiles.is_none() {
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
    // Private streets (#92) as a server with this map, its landmarks
    // and its hierarchy would have them.
    let marks = sidewinder_core::rider_ends::Marks {
        landmarks: rider_alt.exists().then(|| landmarks::rider_ends_mark(&rider_alt)),
        hierarchy: pool.as_ref().and_then(|p| p.rider_ends()),
    };
    let rider_ends = rider_rule(&g, &graph, marks);
    let trips: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(&trips)?)?;
    let mut results = serde_json::Map::new();
    let mut held = 0usize;
    for (name, pts) in &trips {
        let pts: Vec<[f64; 2]> = serde_json::from_value(pts.clone())?;
        let mut p = Planner::new(&g, &m, &snapper).with_rider_ends(rider_ends).with_hierarchy(pool.clone());
        // As `serve` budgets a map without landmarks (#87, 7b): a
        // long leg with no close estimate may settle 16 M.
        if hierarchy
            && !use_alt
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
                plan_tuned(&mut p, &others.0, &others.1, pts[0], pts[pts.len() - 1], exact)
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
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if let Some(obj) = answer.as_object_mut()
            && !times.is_empty()
        {
            obj.insert("ms".into(), json!(times[times.len() / 2]));
        }
        eprintln!(
            "{name:45} {}",
            answer.get("distance").map_or("error".to_string(), |d| format!(
                "{:.2} mi  {:.1} ms",
                d.as_f64().unwrap_or(0.0) / 1609.344,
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

/// A custom profile's leg under its detour cap, as the server would plan it
/// (historical notes): retries under the same rules keep the tuned
/// landmarks, or the hierarchy's potential, and their divisor (they only
/// raise the distance influence), and Direct's reference search gets
/// Direct's own (the planner's hierarchy's, where it has one).
fn plan_tuned(
    p: &mut Planner,
    sets: &[std::sync::Arc<landmarks::Landmarks>],
    catalogs: &[std::sync::Arc<sidewinder_core::landmark_tiles::Catalog>],
    a: [f64; 2],
    b: [f64; 2],
    exact: bool,
) -> Result<route::Route> {
    let (g, m) = (p.g, p.m);
    let pool = p.hierarchy.clone();
    let not_near = "One of those points isn't near a street or path. Try moving it.";
    let sa = p.snapper.snap(g, m, a, sidewinder_core::plan::SNAP_M).context(not_near)?;
    let sb = p.snapper.snap(g, m, b, sidewinder_core::plan::SNAP_M).context(not_near)?;
    // `--exact` searches Direct's reference exactly too, so landmarks on and
    // off can be compared.
    let found = sidewinder_core::plan::capped(&mut p.search, g, m, &sa, &sb, |mut q| {
        let same = q.rules == m.p.rules;
        if exact && !same {
            q.long_leg_weight = 1.0;
            q.tile_leg_weight = 1.0;
        }
        let mut r = cost::Metric::lazy(g, q).with_overlay_from(m);
        if same {
            r.alt = m.alt.clone();
            r.tiles = m.tiles.clone();
        } else {
            r.tiles = sidewinder_core::landmark_tiles::pick(catalogs, &r.p);
            r.alt = landmarks::pick(sets, &r.p);
        }
        // The hierarchy's estimate for each retry's model, as the server's.
        let potential = match &pool {
            Some(pool) => pool.potential_for(g, &r.p),
            None if same => m.potential.clone(),
            None => None,
        };
        Box::new(r.with_potential(potential))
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
