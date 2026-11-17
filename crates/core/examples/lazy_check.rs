//! Offline weight-bit audit on a real map; also prepares an old map's
//! explicit all-unknown sidewalk sidecar for the CLI walking benchmark.
use sidewinder_core::{
    cost::{Metric, Overlay, Params},
    graph,
    search::sides::Facts,
};
use std::{path::Path, sync::Arc};
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let path = Path::new(&args[1]);
    let g = graph::load(path)?;
    if args.get(2).is_some_and(|x| x == "unknown-sides") {
        anyhow::ensure!(g.way_sides.is_empty(), "map already has side facts");
        let sidecar = std::path::PathBuf::from(format!("{}.sides", path.display()));
        anyhow::ensure!(!sidecar.exists(), "refusing to replace an existing sidecar");
        Facts { ways: vec![0; g.ways.len()] }.write(&g, &sidecar)?;
        println!("{} ways, explicitly unknown sides", g.ways.len());
        return Ok(());
    }
    for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
        let p = Params::builtin(name, None)?;
        let cached = Metric::cached(&g, p.clone());
        let lazy = Metric::lazy(&g, p);
        let overlay = Arc::new(Overlay::new((0..g.n_edges() as u32).step_by(97).map(|e| (e, 123.25)).collect()));
        for (c, l) in [
            (cached.clone(), lazy.clone()),
            (cached.with_overlay(overlay.clone()), lazy.with_overlay(overlay)),
        ] {
            for de in 0..g.n_edges() as u32 * 2 {
                assert_eq!(c.weight(de).to_bits(), l.weight(de).to_bits(), "{name} direction {de}");
                assert_eq!(c.seconds(de).to_bits(), l.seconds(de).to_bits(), "{name} seconds {de}");
            }
        }
        println!(
            "{name}: {} directions, weights and seconds bit-identical with/without overlay; bounds cached={} lazy={}",
            g.n_edges() * 2,
            cached.min_per_m,
            lazy.min_per_m
        );
    }
    Ok(())
}
