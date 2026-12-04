//! Islands of the map (#99): the pieces a bike or a walker can't leave, their
//! sizes, and how far each is from the main network; with `CITIES=1`, how
//! often a random point in four Missouri cities snaps onto one; with
//! `PAIRS=1`, trips out of the islands for `bench/islands.py`; and for each
//! `lng,lat` after the graph, where it snaps and how far the main network is.
//!
//!     cargo run --release -p sidewinder-core --example islands -- data/graphs/missouri.byway
//!     CITIES=1 cargo run --release -p sidewinder-core --example islands -- data/graphs/missouri.byway
//!     cargo run --release -p sidewinder-core --example islands -- data/graphs/illinois.byway -87.9048,41.9786
//!
//! Components are worked out as `snap::islands` does (a junction with a
//! barrier closed to the traveller joins nothing); "main" is the largest.

use sidewinder_core::cost::{self, Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{self, RoadClass};
use sidewinder_core::snap::Snapper;

fn components(g: &Graph, can: fn(&Graph, u32) -> bool, blocks: u16) -> Vec<u32> {
    let n = g.n_nodes();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(parent: &mut [u32], mut x: u32) -> u32 {
        while parent[x as usize] != x {
            parent[x as usize] = parent[parent[x as usize] as usize];
            x = parent[x as usize];
        }
        x
    }
    let usable = |e: usize| can(g, (e * 2) as u32) || can(g, (e * 2 + 1) as u32);
    let open = |v: u32| g.node_flags[v as usize] & u32::from(blocks) == 0;
    for e in 0..g.n_edges() {
        let (a, b) = (g.edge_from[e], g.edge_to[e]);
        if usable(e) && open(a) && open(b) {
            let (a, b) = (find(&mut parent, a), find(&mut parent, b));
            if a != b {
                parent[a as usize] = b;
            }
        }
    }
    (0..g.n_edges())
        .map(|e| {
            let end = [g.edge_from[e], g.edge_to[e]].into_iter().find(|&v| open(v));
            match end {
                Some(v) if usable(e) => find(&mut parent, v),
                _ => u32::MAX,
            }
        })
        .collect()
}

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("a graph");
    let g: &'static Graph = Box::leak(Box::new(graph::load(std::path::Path::new(&path))?));
    let snapper = Snapper::new(g);
    let cities: [(&str, [f64; 4]); 4] = [
        ("St. Louis", [-90.40, 38.52, -90.18, 38.72]),
        ("Kansas City", [-94.65, 38.95, -94.45, 39.15]),
        ("Columbia", [-92.40, 38.90, -92.28, 39.00]),
        ("Springfield", [-93.36, 37.13, -93.22, 37.25]),
    ];
    for (label, foot, profile, can, blocks) in [
        ("bike", false, "safer", cost::bike_usable as fn(&Graph, u32) -> bool, kinds::N_BLOCKS_BIKE),
        ("foot", true, "walk-chill", cost::foot_usable as fn(&Graph, u32) -> bool, kinds::N_BLOCKS_FOOT),
    ] {
        let comp = components(g, can, blocks);
        let mut size: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        for &c in &comp {
            if c != u32::MAX {
                *size.entry(c).or_default() += 1;
            }
        }
        let mut sizes: Vec<(u32, u32)> = size.iter().map(|(&c, &s)| (s, c)).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let main = sizes[0].1;
        let usable_edges: u64 = sizes.iter().map(|s| u64::from(s.0)).sum();
        println!(
            "== {label}: {} usable stretches, main network {} ({:.2}%)",
            usable_edges,
            sizes[0].0,
            100.0 * f64::from(sizes[0].0) / usable_edges as f64
        );
        for (lo, hi) in [
            (1, 10),
            (10, 50),
            (50, 200),
            (200, 500),
            (500, 1000),
            (1000, 2000),
            (2000, 5000),
            (5000, u32::MAX),
        ] {
            let these: Vec<_> = sizes.iter().skip(1).filter(|s| s.0 >= lo && s.0 < hi).collect();
            let edges: u64 = these.iter().map(|s| u64::from(s.0)).sum();
            println!("  islands of {lo}..{hi}: {} ({} stretches)", these.len(), edges);
        }
        let m = Metric::lazy(g, Params::builtin(profile, None)?);
        let snappable = |e: u32| {
            let wi = g.way_of(e * 2);
            (m.usable(e * 2) || m.usable(e * 2 + 1))
                && !snapper.on_island(e, foot)
                && !matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk)
                && !wi.has(graph::W_TUNNEL)
                && !wi.has(graph::W_FERRY)
        };
        // How far the main network is from a point: nearest snappable main stretch.
        let to_main = |p: [f64; 2], radius: f64| -> Option<f64> {
            snapper
                .near(g, &m, p, radius)
                .into_iter()
                .find(|c| comp[c.edge as usize] == main && snappable(c.edge))
                .map(|c| f64::from(c.dist_m))
        };
        // The big islands (200 or more, which snapping doesn't skip): where, and how far from main.
        println!("  islands of 200 or more (snappable), largest first: size, where, metres to main (min / median over 20 stretches)");
        let mut members: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
        for (e, &c) in comp.iter().enumerate() {
            if c != u32::MAX && c != main && size[&c] >= 200 {
                members.entry(c).or_default().push(e as u32);
            }
        }
        for &(s, c) in sizes.iter().skip(1).filter(|s| s.0 >= 200) {
            let es = &members[&c];
            let step = (es.len() / 20).max(1);
            let mut ds: Vec<f64> = es
                .iter()
                .step_by(step)
                .take(20)
                .map(|&e| {
                    let p = g.edge_points(e as usize)[0];
                    to_main([graph::to_deg(p[0]), graph::to_deg(p[1])], 3000.0).unwrap_or(f64::INFINITY)
                })
                .collect();
            ds.sort_by(f64::total_cmp);
            let p = g.edge_points(es[0] as usize)[0];
            println!(
                "    {s:6}  {:.5},{:.5}  {:.0} / {:.0}",
                graph::to_deg(p[0]),
                graph::to_deg(p[1]),
                ds[0],
                ds[ds.len() / 2]
            );
        }
        // Trips out of those islands, for routing (`PAIRS=1`): from the middle
        // of up to 40 of each island's stretches to the nearest street of the
        // main network within 3 km, as JSON lines.
        if std::env::var("PAIRS").is_ok() {
            for &(s, c) in sizes.iter().skip(1).filter(|s| s.0 >= 200) {
                let es = &members[&c];
                for &e in es.iter().step_by((es.len() / 40).max(1)).take(40) {
                    let p = sidewinder_core::snap::snap_at(g, e, 0, 0.5, 0.0).point;
                    let near = snapper.near(g, &m, p, 3000.0);
                    let Some(q) = near.iter().find(|c| comp[c.edge as usize] == main && snappable(c.edge)) else {
                        continue;
                    };
                    let qp = sidewinder_core::snap::snap_at(g, q.edge, q.seg, q.t, 0.0).point;
                    println!(
                        "PAIR {}",
                        serde_json::json!({"mode": if foot { "walk" } else { "bike" }, "island": s, "from": p, "to": qp, "toMain": q.dist_m.round()})
                    );
                }
            }
        }
        // Points given after the graph, as lng,lat: where each snaps, and how far main is.
        for arg in std::env::args().skip(2) {
            let v: Vec<f64> = arg.split(',').map(|x| x.parse().unwrap()).collect();
            let p = [v[0], v[1]];
            match snapper.snap(g, &m, p, sidewinder_core::plan::SNAP_M) {
                Some(s) => println!(
                    "  {arg}: snapped {:.0} m onto an island of {}, main {:?} m",
                    s.dist_m,
                    size[&comp[s.edge as usize]],
                    to_main(p, 3000.0).map(|d| d.round())
                ),
                None => println!("  {arg}: not near"),
            }
        }
        if std::env::var("CITIES").is_err() {
            continue;
        }
        // Random points in four cities, snapped as /v1/route snaps them.
        let mut rng: u64 = 0x9e3779b97f4a7c15;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 11) as f64 / (1u64 << 53) as f64
        };
        for (city, b) in cities {
            let n = 20_000;
            let mut off_main = Vec::new();
            for _ in 0..n {
                let p = [b[0] + next() * (b[2] - b[0]), b[1] + next() * (b[3] - b[1])];
                let Some(s) = snapper.snap(g, &m, p, sidewinder_core::plan::SNAP_M) else {
                    continue;
                };
                let c = comp[s.edge as usize];
                if c != main {
                    let d = to_main(p, 3000.0).unwrap_or(f64::INFINITY);
                    off_main.push((size[&c], f64::from(s.dist_m), d, p));
                }
            }
            println!("  {city}: {} of {n} random points snap off the main network", off_main.len());
            off_main.sort_by(|a, b| (a.2 - a.1).total_cmp(&(b.2 - b.1)));
            for (s, d0, d1, p) in &off_main {
                println!(
                    "    island {s:6}  snapped {d0:5.0} m, main {d1:5.0} m, extra {:5.0} m  at {:.5},{:.5}",
                    d1 - d0,
                    p[0],
                    p[1]
                );
            }
        }
    }
    Ok(())
}
