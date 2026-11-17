//! Offline #43 inventory: cargo run --release -p sidewinder-core --example median_links -- MAP [west,south,east,north]
//! The optional box limits examples only; counts always cover the whole map.
use serde_json::json;
use sidewinder_core::{graph, median_links};
use std::collections::BTreeSet;

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("graph path");
    let bbox = std::env::args().nth(2).map(|s| {
        let v: Vec<f64> = s.split(',').map(|x| x.parse().expect("coordinate")).collect();
        <[f64; 4]>::try_from(v).expect("west,south,east,north")
    });
    let g = graph::load(std::path::Path::new(&path))?;
    let (mut count, mut rejected) = (0, 0);
    let (mut examples, mut through_examples) = (Vec::new(), Vec::new());
    for first in 0..g.n_edges() as u32 * 2 {
        let Some(c) = median_links::candidate(&g, first) else { continue };
        if first > c.last ^ 1 {
            continue;
        } // one count per undirected chain
        let (total, rows) = if c.through_road {
            (&mut rejected, &mut through_examples)
        } else {
            (&mut count, &mut examples)
        };
        *total += 1;
        let mut ways = BTreeSet::new();
        let mut de = first;
        loop {
            ways.insert(g.way_of(de).osm_id);
            if de == c.last {
                break;
            }
            de = *g.out_arcs(g.head(de)).iter().find(|&&a| a != de ^ 1).unwrap();
        }
        let from = g.coord(g.tail(first));
        let inside = bbox.is_none_or(|[w, s, e, n]| from[0] >= w && from[0] <= e && from[1] >= s && from[1] <= n);
        // Include the reported Delhi link even if it is not among the first five.
        if (inside && rows.len() < 5) || ways.contains(&77885886) {
            let coord = |v| g.node_coord[v as usize].map(graph::to_deg);
            rows.push(json!({"ways": ways, "from": coord(g.tail(first)), "to": coord(g.head(c.last)), "length_m": c.length}));
        }
    }
    println!(
        "{}",
        json!({"graph":path, "median_links":count, "through_rejected":rejected, "examples":examples, "through_examples":through_examples})
    );
    Ok(())
}
