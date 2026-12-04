//! Minimal `sidewinder-osm` example: scan all ways in an `.osm.pbf` extract
//! in parallel across every CPU core and print the top `highway=*` counts.
//!
//! Run on the bundled fixture:
//!
//!     cargo run --release -p sidewinder-osm --example count_highways -- \
//!       tests/fixtures/tower-grove.osm.pbf

use anyhow::{Context, Result, ensure};
use sidewinder_osm::Pbf;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ensure!(args.len() == 1, "usage: count_highways <extract.osm.pbf>");

    let started = Instant::now();
    let path = Path::new(&args[0]);
    let pbf = Pbf::open(path).with_context(|| format!("opening {}", path.display()))?;
    let ranges = pbf.ranges()?;

    let per_block: Vec<HashMap<String, u64>> = pbf.each(ranges.ways.clone(), |_seq, block| {
        let mut counts: HashMap<String, u64> = HashMap::new();
        block.ways(|w| {
            for kv in block.tags(w.tags) {
                let (k, v) = kv?;
                if k == "highway" {
                    *counts.entry(v.to_string()).or_insert(0) += 1;
                    break;
                }
            }
            Ok(())
        })?;
        Ok(counts)
    })?;

    let mut totals: HashMap<String, u64> = HashMap::new();
    for map in per_block {
        for (k, v) in map {
            *totals.entry(k).or_insert(0) += v;
        }
    }
    let mut rows: Vec<(String, u64)> = totals.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let sum: u64 = rows.iter().map(|(_, n)| *n).sum();
    println!("{} highway ways in {:.1?}:", sum, started.elapsed());
    for (kind, count) in rows.into_iter().take(15) {
        println!("  {kind:<20} {count:>8}");
    }
    Ok(())
}
