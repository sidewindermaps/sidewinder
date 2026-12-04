//! `sidewinder pin`: keep maps' search and answer sections in memory.
use crate::{gib, peak_rss_mb};
use anyhow::{Result, bail};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::landmarks;
use sidewinder_server as serve;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Built map file to pin or warm; repeatable.
    #[arg(long, required = true)]
    graph: Vec<PathBuf>,
    /// Also fault Safer landmarks into the page cache (not locked).
    #[arg(long)]
    warm: bool,
    /// Exit after locking and warming (for measurement) instead of holding open.
    #[arg(long)]
    once: bool,
    /// Fault sections into the OS page cache without calling mlock.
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
            match warm_landmarks(path) {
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
    // SAFETY: `s` is a valid readable slice backed by an mmap whose lifetime
    // spans this process; `mlock` only locks the address range in RAM.
    if !s.is_empty() && unsafe { libc::mlock(s.as_ptr().cast(), s.len()) } != 0 {
        bail!(
            "can't lock {name} ({:.2} GiB): {}; raise RLIMIT_MEMLOCK (e.g. LimitMEMLOCK=infinity)",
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
    // SAFETY: `sysconf(_SC_PAGESIZE)` takes no pointers and is thread-safe.
    let raw_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = usize::try_from(raw_page).ok().filter(|&p| p > 0).unwrap_or(4096);
    for i in (0..s.len()).step_by(page) {
        // SAFETY: `i < s.len()`, so `&s[i]` is valid and aligned for `u8`.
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

/// Warm Calm's landmarks, the ones most trips use, from validated loader
/// slices: its tiles (L03), or else its continental set (or the first set).
/// With the rebuild's full sets, Direct, Explore and car stay cold. The caller
/// must treat errors as best effort, keeping all graph pins alive.
fn warm_landmarks(path: &std::path::Path) -> Result<(usize, &'static str)> {
    let g = graph::load(path)?;
    let loaded = landmarks::load_all(&landmarks::path_for(path), &g)?;
    let calm = serve::model_for_landmarks(&cost::Params::builtin("safer", None)?, &loaded.sets, &loaded.tiles);
    let mut sections: Vec<&'static [u8]> = Vec::new();
    if let Some((catalog, _)) = sidewinder_core::landmark_tiles::pick(&loaded.tiles, &calm) {
        sections.extend(catalog.tables().iter().flat_map(|t| t.mapped_sections()));
    } else if let Some(set) = landmarks::pick(&loaded.sets, &calm).map(|(s, _)| s).or_else(|| loaded.sets.first().cloned()) {
        sections.extend(set.mapped_sections());
    }
    Ok((sections.into_iter().map(read_in).sum(), loaded.format))
}
