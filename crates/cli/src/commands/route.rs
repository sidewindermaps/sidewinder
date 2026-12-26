//! `sidewinder route`: one route, with its turns.
use crate::gpx::{self, GpxPoint, GpxWaypoint};
use crate::maps::{load_hierarchy, rider_rule};
use crate::{PartGuard, parse_point, peak_rss_mb, unique_part_path};
use anyhow::Result;
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::instructions;
use sidewinder_core::plan::Planner;
use sidewinder_core::snap;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to route on.
    #[arg(long)]
    graph: PathBuf,
    /// A built-in profile's model by name, as `Params::builtin` has them
    /// (safer by default). Not with --mode, --profile or --modifiers.
    #[arg(long)]
    model: Option<String>,
    /// Changes to the model, as JSON: '{"cross_busy": 0}'.
    #[arg(long)]
    params: Option<String>,
    /// How you travel: bike, walk or car (foot works too).
    #[arg(long)]
    mode: Option<String>,
    /// A built-in profile of the mode: bike safer, direct, explore, scofflaw
    /// or blank; walk chill, direct, explore or blank; car fastest,
    /// no-highways, fewer-turns or blank. The old ids (calm, wander, alleycat,
    /// no-motorways) work.
    #[arg(long)]
    profile: Option<String>,
    /// The profile's preferences, as JSON: '{"parks": 1.5}' (see
    /// `route-trips --preferences`).
    #[arg(long, alias = "tune")]
    preferences: Option<String>,
    /// Facts about this rider or drive, as JSON: '{"newRider": true, "cargo":
    /// false, "stepFree": false, "avoidTolls": false, "avoidFerries": false}'.
    #[arg(long)]
    modifiers: Option<String>,
    /// Start coordinate as `lon,lat` in decimal degrees.
    #[arg(long, allow_hyphen_values = true)]
    from: String,
    /// Destination coordinate as `lon,lat` in decimal degrees.
    #[arg(long, allow_hyphen_values = true)]
    to: String,
    /// Optional path to write the planned route as GPX 1.1.
    #[arg(long)]
    gpx: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        model,
        params,
        mode,
        profile,
        preferences,
        modifiers,
        from,
        to,
        gpx: gpx_out,
    } = args;
    let p = if model.is_some() || (mode.is_none() && profile.is_none() && modifiers.is_none()) {
        anyhow::ensure!(
            mode.is_none() && profile.is_none() && modifiers.is_none(),
            "--model names a model whole: don't give --mode, --profile or --modifiers with it"
        );
        let p = cost::Params::builtin(model.as_deref().unwrap_or("safer"), params.as_deref())?;
        match preferences.as_deref() {
            Some(json) => sidewinder_core::preferences::on(&p, model.as_deref().unwrap_or("safer"), json)?,
            None => p,
        }
    } else {
        anyhow::ensure!(params.is_none(), "--params changes a model named with --model");
        model_from_words(
            mode.as_deref().unwrap_or("bike"),
            profile.as_deref(),
            modifiers.as_deref(),
            preferences.as_deref(),
        )?
    };
    let t0 = Instant::now();
    let g = graph::load(&graph)?;
    let mut m = cost::Metric::new(&g, p);
    let t_metric = t0.elapsed();
    let snapper = snap::Snapper::new(&g);
    let t_snap = t0.elapsed() - t_metric;
    // Private streets at a trip's ends, matching `serve` on this map.
    let pool = load_hierarchy(&g, &graph);
    if let Some(ref pool) = pool {
        let potential = pool.potential_for(&g, &m.p);
        let turn_table = pool.turn_table_for(&g, &m.p);
        let cert_turn_table = if turn_table.is_none() {
            pool.certifying_turn_table_for(&g, &m.p)
        } else {
            None
        };
        m = m
            .with_potential(potential)
            .with_turn_table(turn_table)
            .with_certifying_turn_table(cert_turn_table);
    }
    let marks = sidewinder_core::rider_ends::Marks {
        hierarchy: pool.as_ref().and_then(|p| p.rider_ends()),
    };
    let rider_ends = rider_rule(&g, &graph, marks);
    let mut p = Planner::new(&g, &m, &snapper).with_rider_ends(rider_ends).with_hierarchy(pool);
    let t = Instant::now();
    let r = p.plan_capped(parse_point(&from)?, parse_point(&to)?)?;
    let took = t.elapsed();
    let dist = if r.distance >= 1000.0 {
        format!("{:.2} km", r.distance / 1000.0)
    } else {
        format!("{:.0} m", r.distance)
    };
    println!(
        "{dist}, {:.0} min, up {:.0} m, down {:.0} m; {} directions settled in {:.1?} (metric {:.1?}, snap index {:.1?}); peak memory {:.0} MB",
        r.time / 60.0,
        r.ascent,
        r.descent,
        r.settled,
        took,
        t_metric,
        t_snap,
        peak_rss_mb()
    );
    let steps = instructions::instructions(&g, p.leg.as_ref().unwrap_or(&m), &r);
    for i in &steps {
        println!("  {:>6.0} m  [{:>3}] {}", i.distance, i.sign, i.text());
    }
    if let Some(out_path) = gpx_out {
        let pts: Vec<GpxPoint> = r
            .coords
            .iter()
            .enumerate()
            .map(|(idx, &[lon, lat])| GpxPoint {
                lon,
                lat,
                ele: r.ele.get(idx).copied(),
            })
            .collect();
        let mut waypoints = Vec::new();
        if let Some(&[lon, lat]) = r.coords.first() {
            waypoints.push(GpxWaypoint {
                lon,
                lat,
                name: Some("Start".into()),
            });
        }
        if let Some(&[lon, lat]) = r.coords.last() {
            waypoints.push(GpxWaypoint {
                lon,
                lat,
                name: Some("Finish".into()),
            });
        }
        let route_pts: Vec<GpxWaypoint> = steps
            .iter()
            .filter_map(|step| {
                let &[lon, lat] = r.coords.get(step.from)?;
                Some(GpxWaypoint {
                    lon,
                    lat,
                    name: Some(step.text()),
                })
            })
            .collect();
        let title = format!("Sidewinder route ({dist})");
        let xml = gpx::format_gpx(&title, &pts, &waypoints, &route_pts);
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut part = PartGuard::new(unique_part_path(&out_path, "route.gpx"));
        std::fs::write(part.path(), xml)?;
        std::fs::rename(part.path(), &out_path)?;
        part.disarm();
    }

    Ok(())
}

/// A model from a request's own words: the mode, a built-in profile's id (the
/// old ids calm, wander, alleycat and no-motorways work too), the modifiers and
/// the preferences. The modifiers are the rider's and the trip's facts, which
/// are never saved in a profile.
fn model_from_words(mode: &str, profile: Option<&str>, modifiers: Option<&str>, preferences: Option<&str>) -> Result<cost::Params> {
    let mut parsed_modifiers = sidewinder_core::preferences::Modifiers::default();
    if let Some(json) = modifiers {
        let v: serde_json::Value = serde_json::from_str(json).map_err(|e| anyhow::anyhow!("Couldn't read those modifiers: {e}"))?;
        let object = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("The modifiers are a JSON object: {{\"newRider\": true}}"))?;
        for (key, value) in object {
            let flag = value.as_bool().ok_or_else(|| anyhow::anyhow!("The modifier {key} is true or false."))?;
            match key.as_str() {
                "newRider" => parsed_modifiers.new_rider = flag,
                "cargo" => parsed_modifiers.cargo = flag,
                "stepFree" => parsed_modifiers.step_free = flag,
                "avoidTolls" => parsed_modifiers.avoid_tolls = flag,
                "avoidFerries" => parsed_modifiers.avoid_ferries = flag,
                other => anyhow::bail!("There's no modifier called {other}: newRider, cargo, stepFree, avoidTolls or avoidFerries."),
            }
        }
    }
    // v1's names for the same modes and profiles still work here.
    let mode = match mode {
        "foot" => "walk",
        other => other,
    };
    let profile = profile.map(|id| match (mode, id) {
        ("bike", "calm") => "safer",
        ("bike", "alleycat") => "scofflaw",
        ("walk", "calm") => "chill",
        ("bike" | "walk", "wander") => "explore",
        ("car", "direct") => "fastest",
        ("car", "no-motorways") => "no-highways",
        (_, other) => other,
    });
    let words = |e: String| {
        if e.starts_with("There's no ") && e.ends_with(" mode.") {
            anyhow::anyhow!(e.replace(" mode.", " mode: bike, walk or car."))
        } else {
            anyhow::anyhow!(e)
        }
    };
    let (mode, start, base) = sidewinder_core::preferences::start(mode, profile).map_err(words)?;
    parsed_modifiers.validate(mode).map_err(|e| anyhow::anyhow!(e))?;
    let pref_mode = sidewinder_core::preferences::Mode::from_name(mode).expect("start returns a known mode");
    let prefs = match preferences {
        Some(json) => sidewinder_core::preferences::Preferences::parse(pref_mode, json)?,
        None => sidewinder_core::preferences::Preferences::none(pref_mode),
    };
    Ok(sidewinder_core::preferences::finish(mode, start, &base, prefs, parsed_modifiers)
        .map_err(words)?
        .params)
}
