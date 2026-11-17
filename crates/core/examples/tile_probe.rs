//! How tight a trip's landmark bounds are: along the model's best route, the
//! true cost still to go beside the straight line's, the tile's and the
//! continental set's bounds, and each tile landmark's bound at the start.
//!
//!     tile_probe GRAPH MODEL LON,LAT LON,LAT
use anyhow::{Context, Result};
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, haversine},
    landmarks,
    search::Search,
    snap::Snapper,
};
use std::path::Path;

fn point(s: &str) -> Result<[f64; 2]> {
    let v: Vec<f64> = s.split(',').map(str::parse).collect::<Result<_, _>>()?;
    Ok([v[0], v[1]])
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let path = Path::new(&args[1]);
    let g = graph::load(path)?;
    let p = Params::builtin(&args[2], None)?;
    let (a, b) = (point(&args[3])?, point(&args[4])?);
    let loaded = landmarks::load_all(&landmarks::path_for(path), &g)?;
    let m = Metric::cached(&g, p).with_tiles(&loaded.tiles).with_landmarks(&loaded.sets);
    let snapper = Snapper::new(&g);
    let src = snapper.snap(&g, &m, a, 500.0).context("start")?;
    let dst = snapper.snap(&g, &m, b, 500.0).context("finish")?;
    let found = Search::new(&g).route(&g, &m, &src, &dst).context("no route")?;
    let (es, et) = (src.edge, dst.edge);
    let (enter_f, enter_b) = (g.edge_from[et as usize], g.edge_to[et as usize]);
    let from = g.edge_from[es as usize];
    let tile = m
        .tiles
        .as_ref()
        .and_then(|(c, div)| c.table_for(src.point, dst.point).map(|t| (t, *div, t.active(from, enter_f))));
    let cont = m.alt.as_ref().map(|(lm, div)| (lm, *div, lm.active_count(from, enter_f, 4)));
    println!(
        "weight {:.1}, settled {}, {} directions; tile {:?}, continental {}",
        found.weight,
        found.settled,
        found.des.len(),
        tile.as_ref().map(|(t, div, act)| (t.key, *div, act.clone())),
        cont.as_ref().map_or("none".into(), |(_, div, act)| format!("div {div} active {act:?}"))
    );
    // Cost still to go at the head of each direction, from the end back.
    let n = found.des.len();
    let mut left = vec![0.0f32; n];
    for i in (0..n.saturating_sub(1)).rev() {
        let next = found.des[i + 1];
        let share = if i + 1 == n - 1 { dst.frac as f32 } else { 1.0 };
        let next_w = if next & 1 == 0 { share } else { 1.0 - share };
        let w = if i + 1 == n - 1 { m.weight(next) * next_w } else { m.weight(next) };
        left[i] = left[i + 1] + m.turn(found.des[i], next) + w;
    }
    let k = m.min_per_m;
    println!("{:>6} {:>10} {:>10} {:>10} {:>10}", "at", "true", "straight", "tile", "continent");
    for step in 0..=10 {
        let i = ((n.saturating_sub(1)) * step / 10).min(n - 1);
        let v = g.head(found.des[i]);
        let straight = haversine(g.coord(v), dst.point) as f32 * k;
        let t = tile
            .as_ref()
            .map_or(0.0, |(t, div, act)| t.bound(v, enter_f, act).min(t.bound(v, enter_b, act)) / div);
        let c = cont
            .as_ref()
            .map_or(0.0, |(lm, div, act)| lm.bound(v, enter_f, act).min(lm.bound(v, enter_b, act)) / div);
        println!("{:>5}% {:>10.0} {:>10.0} {:>10.0} {:>10.0}", step * 10, left[i], straight, t, c);
    }
    if let Some((t, div, _)) = &tile {
        let v = g.head(found.des[0]);
        println!("tile landmarks at the start (bound to either end of the last stretch):");
        for (l, &node) in t.nodes.iter().enumerate() {
            let f = t.bound(v, enter_f, &[l]) / div;
            let bk = t.bound(v, enter_b, &[l]) / div;
            println!(
                "  {l} node {node} at {:?}: {:.0} / {:.0}; rows start {:?} end {:?}",
                g.coord(node),
                f,
                bk,
                t.row(v).is_some(),
                t.row(enter_f).is_some()
            );
        }
    }
    Ok(())
}
