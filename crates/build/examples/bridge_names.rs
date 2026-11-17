//! Compare names and every other way fact between two builds of the same PBF.
//! cargo run --release -p sidewinder-build --example bridge_names -- before.byway after.byway
use anyhow::{Result, ensure};
use serde_json::json;
use sidewinder_core::graph::{self, W_BRIDGE};
use std::path::Path;
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(args.len() == 3, "expected before.byway after.byway");
    let a = graph::load(Path::new(&args[1]))?;
    let b = graph::load(Path::new(&args[2]))?;
    ensure!(a.ways.len() == b.ways.len(), "way count changed");
    let mut changed = Vec::new();
    for (wa, wb) in a.ways.iter().zip(b.ways) {
        let (mut x, mut y) = (*wa, *wb);
        ensure!(
            a.name(x.ref_) == b.name(y.ref_) && a.name(x.surface) == b.name(y.surface),
            "ref/surface changed on {}",
            x.osm_id
        );
        if a.name(x.name) != b.name(y.name) {
            ensure!(
                a.name(x.name).is_empty() && y.has(W_BRIDGE),
                "replaced existing/non-bridge name on {}",
                x.osm_id
            );
            changed.push(json!({"way":x.osm_id,"before":a.name(x.name),"after":b.name(y.name)}));
        }
        x.name = 0;
        x.ref_ = 0;
        x.surface = 0;
        y.name = 0;
        y.ref_ = 0;
        y.surface = 0;
        ensure!(bytemuck::bytes_of(&x) == bytemuck::bytes_of(&y), "other facts changed on {}", x.osm_id);
    }
    ensure!(a.facility_facts.len() == b.facility_facts.len(), "facility count changed");
    for (x, y) in a.facility_facts.iter().zip(b.facility_facts) {
        let (mut x, mut y) = (*x, *y);
        ensure!(a.name(x.surface) == b.name(y.surface), "facility surface changed");
        x.surface = 0;
        y.surface = 0;
        ensure!(bytemuck::bytes_of(&x) == bytemuck::bytes_of(&y), "facility facts changed");
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"ways":a.ways.len(),"named":changed.len(),"changes":changed}))?
    );
    Ok(())
}
