//! `price-line`: another engine's line priced under a model (debugging).
use anyhow::Result;
use sidewinder_core::cost;
use sidewinder_core::geo;
use sidewinder_core::graph;
use sidewinder_core::plan::Planner;
use sidewinder_core::snap;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    graph: PathBuf,
    #[arg(long, default_value = "safer")]
    model: String,
    #[arg(long)]
    params: Option<String>,
    /// A JSON list of [lon, lat], e.g. a GraphHopper answer's coords.
    #[arg(long)]
    line: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, model, params, line } = args;
    let p = cost::Params::builtin(&model, params.as_deref())?;
    let g = graph::load(&graph)?;
    let m = cost::Metric::new(&g, p);
    let pts: Vec<[f64; 2]> = serde_json::from_str(&std::fs::read_to_string(&line)?)?;
    // The stretches that lie along the line: every point within 6 m of it.
    let lat0 = pts.iter().map(|p| p[1]).sum::<f64>() / pts.len() as f64;
    let (kx, ky) = (lat0.to_radians().cos() * 111_320.0, 110_540.0);
    let origin = pts[0][0];
    let proj: Vec<(f64, f64)> = pts.iter().map(|p| (geo::unwrap_longitude(origin, p[0]) * kx, p[1] * ky)).collect();
    let near = |x: f64, y: f64| {
        proj.windows(2).any(|s| {
            let (vx, vy) = (s[1].0 - s[0].0, s[1].1 - s[0].1);
            let l2 = vx * vx + vy * vy;
            let f = if l2 > 0.0 {
                (((x - s[0].0) * vx + (y - s[0].1) * vy) / l2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ((x - s[0].0 - f * vx).powi(2) + (y - s[0].1 - f * vy).powi(2)).sqrt() <= 6.0
        })
    };
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(x, y) in &proj {
        x0 = x0.min(x - 20.0);
        y0 = y0.min(y - 20.0);
        x1 = x1.max(x + 20.0);
        y1 = y1.max(y + 20.0);
    }
    let keep: Vec<bool> = (0..g.n_edges())
        .map(|e| {
            g.edge_points(e).iter().all(|p| {
                let (x, y) = (geo::unwrap_longitude(origin, graph::to_deg(p[0])) * kx, graph::to_deg(p[1]) * ky);
                x >= x0 && x <= x1 && y >= y0 && y <= y1 && near(x, y)
            })
        })
        .collect();
    let inside = keep.iter().filter(|&&k| k).count();
    let mut corridor = cost::Metric::cached(&g, m.p.clone());
    corridor.restrict(|e| keep[e]);
    let snapper = snap::Snapper::new(&g);
    let (a, b) = (pts[0], pts[pts.len() - 1]);
    let mut p = Planner::new(&g, &corridor, &snapper);
    let along = p.plan(a, b)?;
    let mut q = Planner::new(&g, &m, &snapper);
    let own = q.plan_capped(a, b)?;
    println!(
        "{} stretches along the line; following it: weight {:.1}, {:.2} mi; Sidewinder's own: weight {:.1}, {:.2} mi",
        inside,
        along.weight,
        along.distance / 1609.344,
        own.weight,
        own.distance / 1609.344
    );
    for (label, r) in [("following the line", &along), ("Sidewinder's own", &own)] {
        println!("{label}:");
        let mut rows: Vec<(String, f64, f64)> = Vec::new();
        for piece in &r.pieces {
            let wi = g.way_of(piece.de);
            let name = format!("{} '{}' net={} lv={}", wi.rc().name(), g.name(wi.name), wi.bike_net, wi.level);
            let full = g.edge_len[(piece.de >> 1) as usize] as f64;
            let w = m.weight(piece.de) as f64 * if full > 0.0 { piece.len / full } else { 0.0 };
            match rows.last_mut() {
                Some(last) if last.0 == name => {
                    last.1 += piece.len;
                    last.2 += w;
                }
                _ => rows.push((name, piece.len, w)),
            }
        }
        for (name, len, w) in rows.iter().filter(|r| r.1 >= 20.0) {
            println!("  {:>6.0} m  w {:>7.1}  per m {:.3}  {}", len, w, w / len, name);
        }
    }

    Ok(())
}
