//! Time mincore on a sparse 30 GiB mapping, without reading its pages.
//! cargo run --release -p sidewinder-server --example resident_bench -- target/resident.byway
use serde_json::json;
use sidewinder_core::sections;
use std::path::PathBuf;
use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let path = PathBuf::from(std::env::args_os().nth(1).expect("an output file under target/"));
    if !path.exists() {
        let mut writer = sections::Writer::new(&path, b"RESBENCH", 1)?;
        writer.reserve("search", 30 * 1024 * 1024 * 1024)?;
        writer.finish()?;
    }
    let sections = sections::read(&path, b"RESBENCH")?;
    let section = sections.get("search").expect("a search section");
    let mut timings = Vec::new();
    let mut resident = 0.0;
    for call in 0..=20 {
        let started = Instant::now();
        resident = std::hint::black_box(sections::resident(&[section]));
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        if call > 0 {
            timings.push(ms);
        }
    }
    let mut sorted = timings.clone();
    sorted.sort_by(f64::total_cmp);
    println!(
        "{}",
        json!({
            "bytes": section.len(), "resident": resident, "calls": 20,
            "median_ms": (sorted[9] + sorted[10]) / 2.0,
            "p95_ms": sorted[18], "samples_ms": timings,
        })
    );
    Ok(())
}
