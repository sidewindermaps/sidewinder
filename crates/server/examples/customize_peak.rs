//! One on-demand customization as the server runs it (#87, milestone 6):
//! its time and the heap it peaks at, with a counting allocator.
//!
//!     cargo run --release -p sidewinder-server --example customize_peak -- \
//!         data/graphs/missouri.byway target/m6/peak 3 '{"parks": 5, "vibrant": 5}'
//!
//! Loads the map and its hierarchy (mapped), opens a region's cache in DIR
//! (emptied first) with the server's runner on THREADS low-priority
//! threads, asks for the custom Safer profile with PREFERENCES, and waits.
//! Prints JSON: seconds, the heap before and at its peak, and the file.
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, only counting bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            PEAK.fetch_max(NOW.fetch_add(l.size(), Ordering::Relaxed) + l.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        NOW.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            if new >= l.size() {
                PEAK.fetch_max(NOW.fetch_add(new - l.size(), Ordering::Relaxed) + new - l.size(), Ordering::Relaxed);
            } else {
                NOW.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    anyhow::ensure!(a.len() >= 5, "usage: GRAPH DIR THREADS PREFERENCES");
    let graph = PathBuf::from(&a[1]);
    let dir = PathBuf::from(&a[2]);
    let threads: usize = a[3].parse()?;
    let prefs: serde_json::Value = serde_json::from_str(&a[4])?;
    let _ = std::fs::remove_dir_all(&dir);
    let g: &'static _ = Box::leak(Box::new(sidewinder_core::graph::load(&graph)?));
    let pool = Arc::new(sidewinder_core::hierarchy::Pool::load(&sidewinder_core::hierarchy::path_for(&graph), g)?);
    let p = sidewinder_core::preferences::resolve("bike", Some("safer"), Some(&prefs), Default::default())
        .map_err(anyhow::Error::msg)?
        .params;
    let key = sidewinder_core::hierarchy::weights::Profile::of(g, "", &p).key_hash();
    let runner = sidewinder_server::customizer::Runner::start(threads, 0, usize::MAX)?;
    let (cache, _) = sidewinder_server::customizer::Cache::open("measure", &dir, 1, g, pool.clone(), runner.clone(), Default::default())?;
    let before = NOW.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let t = Instant::now();
    anyhow::ensure!(cache.request(&key, &p), "not queued");
    while runner.preparing_count("measure") > 0 {
        std::thread::sleep(Duration::from_millis(2));
    }
    let seconds = t.elapsed().as_secs_f64();
    anyhow::ensure!(cache.has(&key), "not made: see the log");
    let peak = PEAK.load(Ordering::Relaxed);
    let arcs = pool.topology().n_arcs();
    println!(
        "{}",
        serde_json::json!({
            "graph": graph.display().to_string(),
            "arcs": arcs,
            "junctions": g.n_nodes(),
            "stretches": g.n_edges(),
            "threads": threads,
            "seconds": seconds,
            "heap_before_bytes": before,
            "heap_peak_bytes": peak,
            "scratch_bytes": peak - before,
            "scratch_bytes_per_arc": (peak - before) as f64 / arcs as f64,
            "file": cache.dir().join(format!("{key}.w")).display().to_string(),
        })
    );
    runner.shutdown(Duration::from_secs(5));
    Ok(())
}
