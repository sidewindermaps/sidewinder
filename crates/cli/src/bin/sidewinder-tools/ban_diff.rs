//! `ban-diff`: compare bike bans between builds by OSM identifiers.
use anyhow::Result;
use sidewinder_core::graph;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    base: PathBuf,
    #[arg(long)]
    car: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args { base, car } = args;
    ban_diff(&base, &car)
}

/// Prototype (#91): bike turn bans on one map and not on another, by OSM ids
/// (from way, via node, to way), split by whether both ways are a bike's.
fn ban_diff(base: &std::path::Path, car: &std::path::Path) -> Result<()> {
    use std::collections::BTreeSet;
    type Bans = BTreeSet<(i64, i64, i64)>;
    let keys = |g: &graph::Graph| -> (Bans, Bans) {
        let (mut bike, mut other) = (BTreeSet::new(), BTreeSet::new());
        for &[a, b] in g.turn_bans {
            let (wa, wb) = (g.way_of(a), g.way_of(b));
            let key = (wa.osm_id, g.node_osm[g.head(a) as usize], wb.osm_id);
            if wa.has(graph::W_BIKE) && wb.has(graph::W_BIKE) {
                bike.insert(key);
            } else {
                other.insert(key);
            }
        }
        (bike, other)
    };
    let (gb, gc) = (graph::load(base)?, graph::load(car)?);
    let ((bb, bo), (cb, co)) = (keys(&gb), keys(&gc));
    let new_bike: Vec<_> = cb.difference(&bb).collect();
    let gone_bike = bb.difference(&cb).count();
    eprintln!(
        "bans between two bike ways: {} -> {} ({} new, {gone_bike} gone); other bans {} -> {}",
        bb.len(),
        cb.len(),
        new_bike.len(),
        bo.len(),
        co.len()
    );
    for k in new_bike.iter().take(12) {
        eprintln!("  new: from way {} via node {} to way {}", k.0, k.1, k.2);
    }
    for k in bb.difference(&cb).take(20) {
        eprintln!("  gone: from way {} via node {} to way {}", k.0, k.1, k.2);
    }
    // What the new bans that name a way no bike may use are.
    let kind = |g: &graph::Graph, id: i64| {
        g.ways_iter().find(|w| w.osm_id == id).map_or("?".to_string(), |w| {
            let who = if w.has(graph::W_BIKE) {
                "bike"
            } else if w.has(graph::W_FOOT) {
                "foot only"
            } else if w.has3(graph::W3_PRIVATE) {
                "private (Alleycat)"
            } else if w.has3(graph::W3_CLOSED) {
                "closed (car only)"
            } else {
                "other"
            };
            format!("{}/{}", w.rc().name(), who)
        })
    };
    let mut kinds: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for k in co.difference(&bo) {
        *kinds.entry(format!("{} -> {}", kind(&gc, k.0), kind(&gc, k.2))).or_default() += 1;
    }
    for (k, n) in &kinds {
        eprintln!("  new other bans {k}: {n}");
    }
    Ok(())
}
