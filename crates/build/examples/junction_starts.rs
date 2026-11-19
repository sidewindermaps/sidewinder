//! Trips from and to the Tower Grove fixture's junctions (every junction of
//! three or more ways, or a sample of about 700), by Safer, by Chill
//! walk and by car, as the server plans them: one line each, with the distance, time,
//! weight and steps. Run it at two commits and compare the lines.
//!
//!     cargo run --release -p sidewinder-build --example junction_starts > out.txt
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::instructions;
use sidewinder_core::plan::Planner;
use sidewinder_core::snap::Snapper;
use std::path::PathBuf;

fn main() {
    let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let ex = sidewinder_build::osm::Extract::read(&pbf, &std::env::temp_dir()).unwrap();
    let g = sidewinder_build::build(ex, None).unwrap().0;
    let snapper = Snapper::new(&g);
    let junctions: Vec<u32> = (0..g.n_nodes() as u32).filter(|&v| g.out_arcs(v).len() >= 3).collect();
    let stride = (junctions.len() / 700).max(1);
    for model in ["safer", "walk-chill", "car"] {
        let m = Metric::new(&g, Params::builtin(model, None).unwrap());
        let mut p = Planner::new(&g, &m, &snapper);
        for (i, &v) in junctions.iter().step_by(stride).enumerate() {
            let w = junctions[(i * 7919 + 13) % junctions.len()];
            if w == v {
                continue;
            }
            let Ok(r) = p.plan_capped(g.coord(v), g.coord(w)) else {
                println!("{model} {v} {w} none");
                continue;
            };
            let ins = instructions::instructions(&g, &m, &r);
            let steps: Vec<String> = ins.iter().map(|x| format!("{}({:.0})", x.text(), x.distance)).collect();
            println!(
                "{model} {v} {w} d={:.2} t={:.1} wt={:.2} steps_t={:.1} empty_end={} | {}",
                r.distance,
                r.time,
                r.weight,
                ins.iter().map(|x| x.time).sum::<f64>(),
                r.pieces.first().is_some_and(|p| p.len < 0.01) || r.pieces.last().is_some_and(|p| p.len < 0.01),
                steps.join("; ")
            );
        }
    }
}
