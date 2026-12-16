//! `sidewinder pin`: keep graphs' search and answer sections in memory.
use crate::{gib, peak_rss_mb};
use anyhow::{Context, Result, bail};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::hierarchy;
use sidewinder_core::hierarchy::weights::{self, ArcWeights};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to pin or warm; repeatable.
    #[arg(long, required = true)]
    graph: Vec<PathBuf>,
    /// Also fault the hierarchy and Safer's weights into the page cache (not locked).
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
        "pinned {:.2} GiB of {} graphs in {:.1?}; peak memory {:.0} MB",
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

/// A weights file beside `hier`: `<hier>.<16 hex digits>` (never `.tt`).
fn is_weights_file(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Validates weights metadata under the same admissibility rules as `Pool`,
/// returning `(params, least_turn, key_hash, key)` if usable.
fn check_weights_meta(meta: &serde_json::Value) -> Result<(cost::Params, bool, String, serde_json::Value)> {
    let key = &meta["key"];
    let params: cost::Params = serde_json::from_value(key["params"].clone()).context("weights key has no parameters")?;
    let least_turn = key["least_turn"].as_bool().context("weights key has no least_turn")?;
    let opened = key["opened"].as_bool().context("weights key has no opened")?;
    if !params.is_car() {
        anyhow::ensure!(opened, "customized with private streets closed");
        anyhow::ensure!(
            meta["rider_ends"]["rules"].as_u64() == Some(sidewinder_core::rider_ends::RULES),
            "customized under another private-street rule"
        );
    }
    anyhow::ensure!(!least_turn || params.nonnegative_turns(), "least turns folded in under a negative turn price");
    let name = meta["profile"].as_str().unwrap_or_default().to_string();
    let decoded = weights::Profile {
        name,
        params: params.clone(),
        least_turn,
        opened,
    };
    Ok((params, least_turn, decoded.key_hash(), decoded.key()))
}

/// Loads Safer's (or the best-bounding / first valid) `.hier.<hash>` weights
/// sidecar without opening any `.tt` files or constructing an inverse rank table.
fn load_weights_to_warm(hier: &Path, g: &graph::Graph, id: &str, arcs: usize) -> Result<weights::Loaded> {
    let safer = cost::Params::builtin("safer", None)?;
    let safer_profile = weights::Profile::of(g, "safer", &safer);
    let safer_hash = safer_profile.key_hash();
    let safer_key = safer_profile.key();
    let safer_path = weights::path_for(hier, &safer_profile);
    if let Ok(loaded) = weights::load(&safer_path, g, id, arcs)
        && let Ok((_, _, hash, key)) = check_weights_meta(&loaded.meta)
        && hash == safer_hash
        && key == safer_key
    {
        return Ok(loaded);
    }
    let dir = match hier.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| format!("listing {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_weights_file(hier, p))
        .collect();
    files.sort();
    let mut first: Option<weights::Loaded> = None;
    let mut best: Option<((f32, f32), weights::Loaded)> = None;
    for file in files {
        let Ok(loaded) = weights::load(&file, g, id, arcs) else {
            continue;
        };
        let Ok((params, least_turn, hash, key)) = check_weights_meta(&loaded.meta) else {
            continue;
        };
        if hash == safer_hash && key == safer_key {
            return Ok(loaded);
        }
        if let Some(b) = cost::bound(&params, &safer, least_turn) {
            let better = best
                .as_ref()
                .is_none_or(|(prev, _)| b.0.total_cmp(&prev.0).then(b.1.total_cmp(&prev.1)).is_lt());
            if better {
                best = Some((b, loaded));
                continue;
            }
        }
        if first.is_none() {
            first = Some(loaded);
        }
    }
    best.map(|(_, w)| w)
        .or(first)
        .with_context(|| format!("{}: no profile weights to warm", hier.display()))
}

/// Warm the graph's hierarchy topology and Safer's weights (the ones most trips
/// use) into the page cache. The caller treats errors as best effort so graph
/// locks stay alive.
fn warm_hierarchy(path: &Path) -> Result<(usize, &'static str)> {
    let g = graph::load(path)?;
    let hier = hierarchy::path_for(path);
    let loaded = hierarchy::load(&hier, &g)?;
    let topo = &loaded.hierarchy;
    let mut bytes = 0usize;
    for slice in [topo.rank.as_bytes(), topo.up_first.as_bytes(), topo.up_head.as_bytes(), topo.parent.as_bytes()] {
        bytes += read_in(slice);
    }
    let picked = load_weights_to_warm(&hier, &g, loaded.id(), topo.n_arcs())?;
    for w in [&picked.up, &picked.down] {
        if let ArcWeights::U16(slice) = w {
            bytes += read_in(slice.as_bytes());
        }
    }
    Ok((bytes, "SWHIER04"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_weights_file_excludes_turn_tables_and_other_sidecars() {
        let hier = Path::new("/data/region.swmap.hier");
        assert!(is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a.tt")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.partial")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44g")));
        assert!(!is_weights_file(hier, Path::new("/data/other.swmap.hier.52555668fec1f44a")));
    }
}
