//! A stretch's part up to a snapped point, as the matrix's tree counts it
//! (the stretch's length times the snap's share, `Snap::frac`) and as a
//! route counts it (`route::assemble`: the length of the line up to the
//! point) (#86). On a real map's short segments the two should agree to well
//! under a metre; the synthetic case was a single 180-degree segment
//! near the pole. Prints the differences over random points on stretches a
//! bike can use.
//!
//!     cargo run --release -p sidewinder-core --example partial_edges -- data/graphs/missouri.byway

use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::search::{Found, Snap};

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("a graph");
    let g: &'static graph::Graph = Box::leak(Box::new(graph::load(std::path::Path::new(&path))?));
    let m = Metric::lazy(g, Params::builtin("safer", None)?);
    let mut rng: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let (mut metres, mut seconds) = (Vec::new(), Vec::new());
    let mut worst = (0.0f64, 0u32);
    while metres.len() < 1_000_000 {
        let e = (next() % g.n_edges() as u64) as u32;
        if !m.usable(e * 2) {
            continue;
        }
        let segs = g.edge_points(e as usize).len() - 1;
        let seg = (next() % segs as u64) as u32;
        let t = (next() >> 11) as f64 / (1u64 << 53) as f64;
        let to = sidewinder_core::snap::snap_at(g, e, seg, t, 0.0);
        let from = Snap {
            original: None,
            ..sidewinder_core::snap::snap_at(g, e, 0, 0.0, 0.0)
        };
        let found = Found {
            weight: 0.0,
            des: vec![e * 2],
            sides: Vec::new(),
            same_edge: true,
            settled: 0,
        };
        let r = sidewinder_core::route::assemble(g, &m, &found, &from, &to);
        let tree_len = f64::from(g.edge_len[e as usize]) * to.frac;
        let tree_secs = f64::from(m.seconds(e * 2)) * to.frac;
        let d = (r.distance - tree_len).abs();
        if d > worst.0 {
            worst = (d, e);
        }
        metres.push(d);
        seconds.push((r.time - tree_secs).abs());
    }
    for (name, v) in [("metres", &mut metres), ("seconds", &mut seconds)] {
        v.sort_by(f64::total_cmp);
        let q = |f: f64| v[((v.len() - 1) as f64 * f) as usize];
        let over = v.iter().filter(|&&x| x >= 0.5).count();
        println!(
            "{name}: {} points; median {:.6}, 99th {:.6}, 99.99th {:.6}, max {:.6}; {over} of 0.5 or more",
            v.len(),
            q(0.5),
            q(0.99),
            q(0.9999),
            q(1.0)
        );
    }
    let p = g.edge_points(worst.1 as usize);
    println!(
        "worst: stretch {} ({} m, {} points, from {:?})",
        worst.1,
        g.edge_len[worst.1 as usize],
        p.len(),
        [graph::to_deg(p[0][0]), graph::to_deg(p[0][1])]
    );
    Ok(())
}
