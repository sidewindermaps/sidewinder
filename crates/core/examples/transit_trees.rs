//! Offline transit access/egress tree timing; no server or sockets.
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
    search::Tree,
    snap::Snapper,
};
use std::{hint::black_box, path::Path, time::Instant};
fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph");
    let g = graph::load(Path::new(&path))?;
    let snapper = Snapper::new(&g);
    for model in ["safer", "walk-direct", "walk-chill"] {
        let m = Metric::lazy(&g, Params::builtin(model, None)?);
        let snaps: Vec<_> = (0..12)
            .map(|i| {
                snapper
                    .snap(&g, &m, [-90.29 + f64::from(i % 4) * 0.02, 38.59 + f64::from(i / 4) * 0.02], 1000.0)
                    .unwrap()
            })
            .collect();
        let mut f = Tree::new(&g);
        let mut b = Tree::new(&g);
        let seconds = if m.p.foot { 900.0 } else { 1200.0 };
        for pass in 0..7 {
            let start = Instant::now();
            let mut settled = 0;
            for s in &snaps {
                f.forward_within(&g, &m, s, seconds, 1_000_000);
                b.backward_within(&g, &m, s, seconds, 1_000_000);
                assert!(f.result().is_ok() && b.result().is_ok());
                settled += f.settled + b.settled;
                black_box((&f, &b));
            }
            println!("{model} {pass} {:.3} {settled}", start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    Ok(())
}
