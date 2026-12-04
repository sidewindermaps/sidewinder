//! `sidewinder pin`: keep maps' search and answer sections in memory.
use crate::{gib, peak_rss_mb};
use anyhow::{Context, Result, bail};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::hierarchy;
use sidewinder_core::hierarchy::weights::ArcWeights;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, required = true)]
    graph: Vec<PathBuf>,
    /// Then read in, once, the hierarchy and Safer's weights: kept if memory
    /// allows, not locked (long trips read them most).
    #[arg(long)]
    warm: bool,
    /// Exit after locking and warming (for measuring), instead of holding.
    #[arg(long)]
    once: bool,
    /// Read the sections in rather than lock them: the server starts warm,
    /// and the pages stay free to give way (NVMe, `pin=no`).
    #[arg(long)]
    no_lock: bool,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph: graphs,
        warm,
        once,
        no_lock,
    } = args;
    let t = Instant::now();
    let mut locked = 0;
    for path in &graphs {
        let (set, missing) = graph::pinned_set(path)?;
        if !missing.is_empty() {
            eprintln!("pin {}: no {} (worked out at start-up instead)", path.display(), missing.join(", "));
        }
        let mut bytes = 0;
        for (name, s) in set {
            if no_lock {
                read_in(s);
            } else {
                lock(s, &name)?;
            }
            bytes += s.len();
        }
        let how = if no_lock { "read in, not locked" } else { "locked" };
        eprintln!("pin {}: {:.2} GiB {how}, {:.1?}", path.display(), gib(bytes), t.elapsed());
        locked += bytes;
    }
    if warm {
        for path in &graphs {
            let t = Instant::now();
            match warm_hierarchy(path) {
                Ok((bytes, format)) => {
                    eprintln!(
                        "warm {}: {bytes} bytes ({format}), {:.2} GiB read in {:.1?}",
                        path.display(),
                        gib(bytes),
                        t.elapsed()
                    );
                }
                Err(e) => {
                    let reason = format!("{e:#}").replace(['\n', '\r'], " ");
                    eprintln!("warm {}: warning: {reason}; skipped warming, keeping graph locks", path.display());
                }
            }
        }
    }
    eprintln!(
        "pinned {:.2} GiB of {} maps in {:.1?}; peak memory {:.0} MB",
        gib(locked),
        graphs.len(),
        t.elapsed(),
        peak_rss_mb()
    );
    if !once {
        loop {
            std::thread::park();
        }
    }

    Ok(())
}

/// Keeps a mapped section in memory until the process ends, reading it in first.
fn lock(s: &[u8], name: &str) -> Result<()> {
    // SAFETY: `s` is a valid live slice of `s.len()` bytes; `mlock` does not
    // mutate memory or retain the pointer past process exit.
    if !s.is_empty() && unsafe { libc::mlock(s.as_ptr().cast(), s.len()) } != 0 {
        bail!(
            "can't lock {name} ({:.2} GiB): {}; the unit needs LimitMEMLOCK=infinity",
            gib(s.len()),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Reads a mapped section into the page cache, a page at a time in order (the
/// kernel reads ahead), without locking it; returns its size.
fn read_in(s: &[u8]) -> usize {
    let mut sum = 0u8;
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and returns the OS page size.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = usize::try_from(page).ok().filter(|&p| p > 0).unwrap_or(4096);
    for i in (0..s.len()).step_by(page) {
        // SAFETY: `i < s.len()`, so `&s[i]` is a valid aligned readable `u8`.
        sum = sum.wrapping_add(unsafe { std::ptr::read_volatile(&s[i]) });
    }
    // Sections are cache-line aligned, not page aligned. The final page can
    // start after the last page-sized step from the section's first byte.
    if let Some(last) = s.last() {
        // SAFETY: `last` is a valid reference to the final byte of `s`.
        sum = sum.wrapping_add(unsafe { std::ptr::read_volatile(last) });
    }
    std::hint::black_box(sum);
    s.len()
}

/// Warm the map's hierarchy topology and Safer's weights (the ones most trips
/// use) into the page cache. The caller treats errors as best effort so graph
/// locks stay alive.
fn warm_hierarchy(path: &std::path::Path) -> Result<(usize, &'static str)> {
    let g = graph::load(path)?;
    let hier = hierarchy::path_for(path);
    let pool = hierarchy::Pool::load(&hier, &g)?;
    let topo = pool.topology();
    let mut bytes = 0usize;
    for slice in [
        topo.rank.as_bytes(),
        topo.up_first.as_bytes(),
        topo.up_head.as_bytes(),
        topo.parent.as_bytes(),
    ] {
        bytes += read_in(slice);
    }
    let safer = cost::Params::builtin("safer", None)?;
    let picked = pool
        .potential_for(&g, &safer)
        .map(|e| e.potentials)
        .or_else(|| pool.profiles.first().map(|p| p.potentials.clone()))
        .with_context(|| format!("{}: no profile weights to warm", hier.display()))?;
    for w in [&picked.up, &picked.down] {
        if let ArcWeights::U16(slice) = w {
            bytes += read_in(slice.as_bytes());
        }
    }
    Ok((bytes, "SWHIER04"))
}
