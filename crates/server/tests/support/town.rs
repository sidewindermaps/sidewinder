//! A town for tests: a jittered grid with busy and moderate streets and
//! signals, and its hierarchy and weights written as a pool. Shared by the
//! server's tests and the crates built on it, with `#[path]`; the including
//! crate has core's test support at `crate::support`.
#![allow(dead_code)]

use crate::support::Network;
use serde_json::json;
use sidewinder_core::cost::Params;
use sidewinder_core::graph::Graph;
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::hierarchy::{self, Junctions, OrderParams, weights};
use sidewinder_core::kinds::{BUSY, MODERATE, QUIET, RoadClass};
use std::sync::Arc;

/// A jittered grid (ties are rare), with busy and moderate streets and
/// signals, so turns and crossings count.
pub fn town() -> &'static Graph {
    let side = 14u32;
    let mut seed = 0x9e37_79b9u32;
    let mut next = |k: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % k
    };
    let nodes: Vec<[i32; 2]> = (0..side * side)
        .map(|i| [((i % side) * 10_000 + next(3000)) as i32, ((i / side) * 10_000 + next(3000)) as i32])
        .collect();
    let mut n = Network::new(&nodes);
    for i in 0..side * side {
        let (x, y) = (i % side, i / side);
        for (to, ok) in [(i + 1, x + 1 < side), (i + side, y + 1 < side)] {
            if ok && next(10) < 9 {
                let s = n.edge(i, to);
                let (level, class) = match (x % 5 == 2 && to == i + side, y % 4 == 1 && to == i + 1, next(6)) {
                    (true, _, _) | (_, true, _) => (BUSY, RoadClass::Primary),
                    (_, _, 0) => (MODERATE, RoadClass::Tertiary),
                    (_, _, 1) => (QUIET, RoadClass::Cycleway),
                    _ => (QUIET, RoadClass::Residential),
                };
                s.way.level = level;
                s.way.road_class = class as u8;
            }
        }
        if next(7) == 0 {
            n.flags[i as usize] = sidewinder_core::kinds::N_SIGNALS;
        }
    }
    Box::leak(Box::new(n.build()))
}

/// `g`'s hierarchy and weights written to `dir`, and read back as a pool.
pub fn write_pool(g: &Graph, dir: &std::path::Path, names: &[&str]) -> Arc<Pool> {
    std::fs::create_dir_all(dir).unwrap();
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(
        &j,
        &OrderParams {
            leaf: 8,
            ..OrderParams::default()
        },
    );
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let hier = dir.join("town.swmap.hier");
    h.write(&hier, &json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for name in names {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize(g, &h, &down, &profile);
        weights::write(&weights::path_for(&hier, &profile), g, &id, &profile, &c, &json!({})).unwrap();
    }
    Arc::new(Pool::load(&hier, g).unwrap())
}
