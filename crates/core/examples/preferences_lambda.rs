//! How much a custom profile lowers stretch costs below a landmark set's model,
//! on a real map: the analytic λ (`cost::lowering`) beside the largest and
//! typical ratios over every usable direction (historical notes).
//!
//!     cargo run --release -p sidewinder-core --example preferences_lambda -- \
//!         GRAPH SET_MODEL SET_PARAMS BASE_MODEL PREFERENCES
//!
//! SET_PARAMS is JSON or `-`; PREFERENCES is the preferences as JSON. A tuned direction a
//! set can't use, while the tuned model can, makes λ infinite.

use sidewinder_core::cost::lowering;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::preferences;
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    anyhow::ensure!(a.len() == 6, "usage: preferences_lambda GRAPH SET_MODEL SET_PARAMS BASE_MODEL PREFERENCES");
    let g = graph::load(Path::new(&a[1]))?;
    let set = Params::builtin(&a[2], (a[3] != "-").then_some(a[3].as_str()))?;
    // A custom profile, even with no preferences (a blank), as v2 resolves it.
    let tuned = Params {
        custom: true,
        ..preferences::on(&Params::builtin(&a[4], None)?, &a[4], &a[5])?
    };
    let analytic = lowering(&set, &tuned, false);
    // What a server's model cache keeps per lazy custom profile: the key (the
    // model as JSON) and the metric, whose signal bits are shared per map.
    let key_bytes = serde_json::to_string(&tuned)?.len();
    let lazy = Metric::lazy(&g, tuned.clone());
    let started = std::time::Instant::now();
    let again = Metric::lazy(&g, tuned.clone());
    let lazy_us = started.elapsed().as_secs_f64() * 1e6;
    drop((lazy, again));
    let (ms, mt) = (Metric::cached(&g, set), Metric::cached(&g, tuned));
    let mut ratios = Vec::with_capacity(g.n_edges() * 2);
    let mut open = 0usize;
    for de in 0..g.n_edges() as u32 * 2 {
        let (ws, wt) = (ms.weight(de), mt.weight(de));
        if !wt.is_finite() {
            continue;
        }
        if !ws.is_finite() {
            open += 1;
            continue;
        }
        if wt > 0.0 {
            ratios.push(ws / wt);
        }
    }
    ratios.sort_by(|x, y| x.total_cmp(y));
    let q = |f: f64| ratios[((ratios.len() - 1) as f64 * f) as usize];
    println!(
        "{}",
        serde_json::json!({
            "graph": a[1], "set": a[2], "set_params": a[3], "base": a[4], "preferences": a[5],
            "analytic_lambda": analytic,
            "max_ratio": if open > 0 { None } else { ratios.last().copied() },
            "directions_set_cannot_use": open,
            "p50": q(0.5), "p90": q(0.9), "p99": q(0.99), "p999": q(0.999),
            "share_lowered": ratios.iter().filter(|&&r| r > 1.0 + 1e-6).count() as f64 / ratios.len() as f64,
            "cache_key_bytes": key_bytes,
            "metric_struct_bytes": std::mem::size_of::<Metric>(),
            "params_struct_bytes": std::mem::size_of::<Params>(),
            "lazy_metric_us": lazy_us,
            "cached_metric_bytes": g.n_edges() * 2 * 4,
        })
    );
    Ok(())
}
