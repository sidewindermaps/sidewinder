//! Paired walking reach/detour trees on Missouri, without a server or sockets.
use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
    search::{Search, Tree},
    snap::Snapper,
};
use std::{path::Path, time::Instant};
fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph");
    let g = graph::load(Path::new(&path))?;
    let snapper = Snapper::new(&g);
    let points: Vec<_> = (0..200)
        .map(|i| [-90.30 + f64::from(i % 20) * 0.10 / 19.0, 38.57 + f64::from(i / 20) * 0.10 / 9.0])
        .collect();
    for model in ["walk-chill", "walk-explore"] {
        let metrics: Vec<_> = [false, true]
            .into_iter()
            .map(|sides| {
                let mut p = Params::builtin(model, None).unwrap();
                p.sides = sides;
                Metric::lazy(&g, p)
            })
            .collect();
        let mut searches = [Search::new(&g), Search::new(&g)];
        let mut trees = [(Tree::new(&g), Tree::new(&g)), (Tree::new(&g), Tree::new(&g))];
        for pass in 0..4 {
            for variant in if pass % 2 == 0 { [0, 1] } else { [1, 0] } {
                let m = &metrics[variant];
                let a = snapper.snap(&g, m, [-90.2555, 38.6075], 500.0).unwrap();
                let b = snapper.snap(&g, m, [-90.234, 38.618], 500.0).unwrap();
                let targets: Vec<_> = points.iter().filter_map(|&p| snapper.snap(&g, m, p, 200.0)).collect();
                let base = searches[variant].route(&g, m, &a, &b).unwrap();
                let (fwd, bwd) = &mut trees[variant];
                for mode in ["reach", "detours"] {
                    let start = Instant::now();
                    let reached = if mode == "reach" {
                        fwd.forward_time_to(&g, m, &a, 1800.0, &targets);
                        targets.iter().filter(|s| fwd.to_point(&g, m, s).is_some_and(|(_, _, t)| t <= 1800.0)).count()
                    } else {
                        let limit = base.weight + 1200.0;
                        fwd.forward(&g, m, &a, b.point, limit);
                        bwd.backward(&g, m, &b, a.point, limit);
                        targets
                            .iter()
                            .filter(|s| fwd.to_point(&g, m, s).zip(bwd.from_point(&g, m, s)).is_some_and(|(a, b)| a.0 + b.0 <= limit))
                            .count()
                    };
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    assert!(fwd.result().is_ok() && bwd.result().is_ok());
                    println!(
                        "{}",
                        json!({"model":model,"sides":variant==1,"pass":pass,"mode":mode,"ms":ms,"settled":fwd.settled+if mode=="detours" {bwd.settled} else {0},"retained_kib":(fwd.bytes()+if mode=="detours" {bwd.bytes()} else {0}) as f64/1024.0,"reached":reached})
                    );
                }
            }
        }
    }
    Ok(())
}
