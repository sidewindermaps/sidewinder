//! Why a drive finds no way through (#91 Step 3): where each end snaps by
//! car, what its stretch is, and how far a drive can get from it, with and
//! without the ends-only rule.
//!
//!     cargo run --release --example car_trap -- GRAPH LON,LAT [LON,LAT ...]
use sidewinder_core::car;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph;
use sidewinder_core::snap::Snapper;
use std::collections::{HashSet, VecDeque};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let g = graph::load(std::path::Path::new(&args[1]))?;
    let m = Metric::cached(&g, Params::builtin("car", None)?);
    let snapper = Snapper::new(&g);
    for p in &args[2..] {
        let v: Vec<f64> = p.split(',').map(|s| s.parse().unwrap()).collect();
        let Some(s) = snapper.snap(&g, &m, [v[0], v[1]], 500.0) else {
            println!("{p}: no street within 500 m");
            continue;
        };
        let e = s.edge;
        let w = g.way_of(e * 2);
        let c = car::way(&g, e * 2).copied().unwrap_or_default();
        println!(
            "{p}: stretch {e} of way {} ({}{}), {:.0} m off; car {}/{} km/h, flags {}, area {:?}",
            w.osm_id,
            w.rc().name(),
            if w.link != 0 { "_link" } else { "" },
            s.dist_m,
            c.fwd,
            c.bwd,
            c.flags,
            car::area_of(&g, e)
        );
        // Directions reachable forward from the stretch: by any car road,
        // and by public roads only (the rule for a drive with no area here).
        for rule in [false, true] {
            let ends = car::Ends::at(&g, e, e);
            let mut seen = HashSet::new();
            let mut queue = VecDeque::new();
            for de in [e * 2, e * 2 + 1] {
                if m.usable(de) {
                    seen.insert(de);
                    queue.push_back(de);
                }
            }
            let mut ends_only_blocked = HashSet::new();
            while let Some(de) = queue.pop_front() {
                if seen.len() > 200_000 {
                    break;
                }
                for &next in g.out_arcs(g.head(de)) {
                    if !m.usable(next) || !m.turn(de, next).is_finite() {
                        continue;
                    }
                    if rule && !ends.admits(&g, next) {
                        ends_only_blocked.insert(g.way_of(next).osm_id);
                        continue;
                    }
                    if seen.insert(next) {
                        queue.push_back(next);
                    }
                }
            }
            println!(
                "  {}: {} directions reached{}; ends-only ways refused: {:?}",
                if rule { "with the ends-only rule" } else { "any car road" },
                seen.len(),
                if seen.len() > 200_000 { " (and more)" } else { "" },
                ends_only_blocked.iter().take(8).collect::<Vec<_>>()
            );
        }
    }
    Ok(())
}
