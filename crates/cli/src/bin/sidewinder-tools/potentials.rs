//! `sidewinder potentials`: node-based CCH-potentials on long legs (#87).
//!
//! Milestone 2's measurement: the junction hierarchy (`junction_order`,
//! built here or read from a `.hier` with `--hier`) customized with each
//! profile's lower-bound metric (`weights::Profile`: private streets open,
//! least turns by bike), its weights kept two ways, rounded down to f32 and
//! to u16 as stored (read from the weights file beside `--hier` where there
//! is one). Each leg is searched on the same snaps and metric with each
//! potential (weighted A* off), and by Dijkstra (no estimate, a far higher
//! work limit) as the reference. One search each: no detour cap, retries or
//! private streets opened at the ends. Milestone 1b's variants (today's
//! landmarks, the plain potential, 1.01) are in its measurement, at e0fc05f.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sidewinder_cli::commands::hierarchy::build::peak_rss;
use sidewinder_core::cost::{self, Metric};
use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
use sidewinder_core::hierarchy::{self, Junctions, OrderParams, weights};
use sidewinder_core::search::{Found, MAX_SETTLED, Search, SearchControl, Snap, potential};
use sidewinder_core::{geo, graph, plan, snap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    pub graph: PathBuf,
    /// Legs as `route-trips` reads them; the first and last point of each.
    #[arg(long)]
    pub trips: PathBuf,
    /// The built-in profiles to make potentials for, comma-separated.
    #[arg(long, default_value = "safer,direct,explore,walk-direct")]
    pub models: String,
    /// A `.hier` to read (`sidewinder hierarchy`'s) instead of building
    /// one, with the u16 weights beside it where they are.
    #[arg(long)]
    pub hier: Option<PathBuf>,
    /// Searches of a leg each way, for the median time (one if over 2 s).
    #[arg(long, default_value_t = 3)]
    pub repeat: usize,
    /// Skip the Dijkstra reference (exactness and turn shares).
    #[arg(long)]
    pub no_reference: bool,
    /// Customize on today's closed network instead of with private
    /// streets open (what that costs; never served: an estimate that
    /// can overestimate a leg opening its own ends).
    #[arg(long)]
    pub closed: bool,
    /// The reference's limit on settled states.
    #[arg(long, default_value_t = 400_000_000)]
    pub reference_limit: usize,
    /// Where to write the JSON (default: stdout).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Threads for ordering and weights (default: every core).
    #[arg(long)]
    pub threads: Option<usize>,
}

/// One search of a leg: its work, time and answer.
fn search(s: &mut Search, g: &graph::Graph, m: &Metric, a: &Snap, b: &Snap, repeat: usize, limit: usize) -> (Value, Option<Found>) {
    s.control = SearchControl {
        max_settled: limit,
        ..SearchControl::default()
    };
    let mut times = Vec::new();
    let mut found = None;
    for _ in 0..repeat.max(1) {
        let t = Instant::now();
        found = s.route(g, m, a, b);
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        // A slow search once is enough.
        if times[0] > 2000.0 {
            break;
        }
    }
    times.sort_by(f64::total_cmp);
    let v = json!({
        "settled": s.settled,
        "ms": times[times.len() / 2],
        "weight": found.as_ref().map(|f| f.weight),
        "too_far": s.gave_up,
        "states": found.as_ref().map(|f| f.des.len()),
    });
    (v, found)
}

/// The potential's bound on the whole leg (the cheapest way over stretches
/// alone, from the start's shares of its stretch), and its backward phase's
/// time.
fn leg_bound(q: &mut potential::Query, p: &Potentials, g: &graph::Graph, m: &Metric, a: &Snap, b: &Snap) -> (f32, f64) {
    let part = |de: u32, share: f64| {
        let w = m.weight(de);
        if w.is_finite() { (f64::from(w) * share) as f32 } else { cost::INF }
    };
    let (et, es) = (b.edge, a.edge);
    let t = Instant::now();
    q.prepare(
        p,
        &[
            (g.edge_from(et as usize), part(et * 2, b.frac)),
            (g.edge_to(et as usize), part(et * 2 + 1, 1.0 - b.frac)),
        ],
    );
    let backward_ms = t.elapsed().as_secs_f64() * 1000.0;
    let f = part(es * 2, 1.0 - a.frac) + q.get(p, g.edge_to(es as usize));
    let r = part(es * 2 + 1, a.frac) + q.get(p, g.edge_from(es as usize));
    (f.min(r), backward_ms)
}

pub fn run(a: Args) -> Result<()> {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(a.threads.unwrap_or(0)).build()?;
    let g = graph::load(&a.graph)?;
    let j = Junctions::of(&g);
    let t = Instant::now();
    let (topology, down, id, source) = match &a.hier {
        Some(path) => {
            let l = hierarchy::load(path, &g).with_context(|| format!("reading {}", path.display()))?;
            let id = l.id().to_string();
            let down = l.down.unwrap_or_else(|| l.hierarchy.down());
            (Arc::new(l.hierarchy), down, id, path.display().to_string())
        }
        None => {
            let order = pool.install(|| hierarchy::junction_order(&j, &OrderParams::default()));
            let h = hierarchy::junction_hierarchy(&j, &order)?;
            let down = h.down();
            let id = h.id();
            (Arc::new(h), down, id, "built".to_string())
        }
    };
    let hier_s = t.elapsed().as_secs_f64();
    let (n, arcs) = (topology.n_states(), topology.n_arcs());
    let depth = topology.depth();
    let hier = json!({
        "source": source,
        "id": id,
        "junctions": n,
        "arcs": arcs,
        "arcs_per_junction": arcs as f64 / n as f64,
        "tree_depth": {"max": depth.0, "mean": depth.1},
        "seconds": hier_s,
    });
    eprintln!("potentials: junction hierarchy {hier}");

    let snapper = snap::Snapper::new(&g);
    let trips: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(&a.trips)?)?;
    let mut search_state = Search::new(&g);
    let mut query = potential::Query::default();
    let mut models = serde_json::Map::new();
    for model in a.models.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let p = cost::Params::builtin(model, None)?;
        let mut profile = weights::Profile::of(&g, model, &p);
        // Today's closed network, for what opening it costs: its own key, so
        // never the file's weights.
        profile.opened &= !a.closed;
        // Customization: each direction's weight, the triangles in f64, then
        // rounded down both ways.
        let t = Instant::now();
        let w = pool.install(|| customize::direction_weights(&profile.metric(&g), profile.least_turn));
        let weights_s = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let exact = pool.install(|| customize::exact(&topology, &down, &j, &w));
        let triangles_s = t.elapsed().as_secs_f64();
        drop(w);
        let f32_pots = Arc::new(Potentials::of_exact(topology.clone(), &exact, Encoding::F32));
        let (u16_pots, from_file) = match &a.hier {
            Some(path) if weights::path_for(path, &profile).exists() => {
                let wpath = weights::path_for(path, &profile);
                let wl = weights::load(&wpath, &g, &id, arcs).with_context(|| format!("reading {}", wpath.display()))?;
                (
                    Arc::new(Potentials {
                        topology: topology.clone(),
                        up: wl.up,
                        down: wl.down,
                    }),
                    Some(wpath.display().to_string()),
                )
            }
            _ => (Arc::new(Potentials::of_exact(topology.clone(), &exact, Encoding::U16)), None),
        };
        let (_, _, counts) = weights::encode_all(&exact);
        drop(exact);
        eprintln!(
            "potentials: {model} customized (least turn {}, opened {}): weights {weights_s:.2} s, triangles {triangles_s:.2} s; u16 {}",
            profile.least_turn,
            profile.opened,
            from_file.as_deref().unwrap_or("rounded here")
        );
        // As the server keeps it: cached for a plain bike profile, lazy on foot.
        let base = if p.foot { Metric::lazy(&g, p.clone()) } else { Metric::cached(&g, p.clone()) };
        let variants: Vec<(&str, Metric, Arc<Potentials>)> = [("f32", f32_pots), ("u16", u16_pots)]
            .into_iter()
            .map(|(name, pots)| {
                let mut m = base.clone();
                m.potential = Some(sidewinder_core::hierarchy::Estimate::exact(pots.clone()));
                (name, m, pots)
            })
            .collect();
        let mut reference = base.clone();
        reference.min_per_m = 0.0;
        let mut legs = serde_json::Map::new();
        for (name, pts) in &trips {
            let pts: Vec<[f64; 2]> = serde_json::from_value(pts.clone())?;
            let (from, to) = (pts[0], pts[pts.len() - 1]);
            let (Some(sa), Some(sb)) = (snapper.snap(&g, &base, from, plan::SNAP_M), snapper.snap(&g, &base, to, plan::SNAP_M)) else {
                eprintln!("{model} {name}: off this map");
                continue;
            };
            let km = geo::haversine(sa.point, sb.point) / 1000.0;
            let mut leg = json!({"straight_km": km});
            for (v, m, pots) in &variants {
                let (mut r, _) = search(&mut search_state, &g, m, &sa, &sb, a.repeat, MAX_SETTLED);
                r["evaluated"] = json!(search_state.potential.evaluated);
                r["ancestors"] = json!(search_state.potential.ancestors);
                r["scratch_bytes"] = json!(search_state.potential.bytes());
                let (bound, backward_ms) = leg_bound(&mut query, pots, &g, &base, &sa, &sb);
                r["backward_ms"] = json!(backward_ms);
                r["bound"] = json!(bound);
                leg[*v] = r;
            }
            if !a.no_reference {
                let (ref_v, found) = search(&mut search_state, &g, &reference, &sa, &sb, 1, a.reference_limit);
                if let Some(f) = &found {
                    let stretches = f.stretch_cost(&base, &sa, &sb);
                    let weight = f64::from(f.weight);
                    leg["turn_share"] = json!((weight - stretches) / weight);
                    for (v, ..) in &variants {
                        if let Some(w) = leg[*v]["weight"].as_f64() {
                            leg[*v]["excess"] = json!(w / weight - 1.0);
                            leg[*v]["exact"] = json!(leg[*v]["weight"] == ref_v["weight"]);
                        }
                        if let Some(b) = leg[*v]["bound"].as_f64() {
                            leg[*v]["bound_share"] = json!(b / weight);
                        }
                    }
                }
                leg["reference"] = ref_v;
            }
            let num = |v: &Value| v.as_f64().unwrap_or(f64::NAN);
            let mut line = format!("{model:11} {name:31} {km:5.0} km |");
            for (v, ..) in &variants {
                let r = &leg[*v];
                line += &format!(
                    " {v} {} {:.0} ms{}{}{} |",
                    r["settled"],
                    num(&r["ms"]),
                    if r["too_far"] == true { " TOO FAR" } else { "" },
                    r["bound_share"].as_f64().map_or(String::new(), |b| format!(" bound {:.2}%", b * 100.0)),
                    r["excess"]
                        .as_f64()
                        .map_or(String::new(), |e| if e.abs() > 1e-6 { format!(" excess {e:+.2e}") } else { String::new() }),
                );
            }
            if let Some(r) = leg.get("reference") {
                line += &format!(" reference {} {:.0} ms", r["settled"], num(&r["ms"]));
            }
            eprintln!("{line}");
            legs.insert(name.clone(), leg);
        }
        let directions = 2 * arcs as u64;
        models.insert(
            model.to_string(),
            json!({
                "key_hash": profile.key_hash(),
                "least_turn": profile.least_turn,
                "opened": profile.opened,
                "customize_s": {"weights": weights_s, "triangles": triangles_s},
                "u16_from": from_file,
                // Up and down per arc.
                "metric_bytes": {"f32": 8 * arcs as u64, "u16": 4 * arcs as u64},
                "counts": counts,
                "saturated_share": counts.saturated as f64 / directions as f64,
                "legs": legs,
            }),
        );
    }
    let summary = json!({
        "graph": a.graph.display().to_string(),
        "trips": a.trips.display().to_string(),
        "threads": pool.current_num_threads(),
        "hierarchy": hier,
        "models": models,
        "peak_rss_bytes": peak_rss(),
    });
    match &a.out {
        Some(out) => std::fs::write(out, serde_json::to_string_pretty(&summary)?)?,
        None => println!("{summary}"),
    }
    Ok(())
}
