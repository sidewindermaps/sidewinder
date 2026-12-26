//! `sidewinder pin`: keep graphs' search and answer sections in memory.
use crate::{gib, peak_rss_mb};
use anyhow::{Context, Result, bail};
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::hierarchy;
use sidewinder_core::hierarchy::turn_table;
use sidewinder_core::hierarchy::weights::{self, ArcWeights};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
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
                Ok(report) => {
                    if report.tt_v2_count > 0 {
                        eprintln!(
                            "warm {}: {} bytes ({}, {} turn-table hot prefixes = {} bytes / {:.2} GiB, hier = {} bytes), {:.2} GiB read in {:.1?}",
                            path.display(),
                            report.total_bytes,
                            report.format,
                            report.tt_v2_count,
                            report.tt_v2_hot_bytes,
                            gib(report.tt_v2_hot_bytes),
                            report.hier_bytes,
                            gib(report.total_bytes),
                            t.elapsed()
                        );
                    } else {
                        eprintln!(
                            "warm {}: {} bytes ({}), {:.2} GiB read in {:.1?}",
                            path.display(),
                            report.total_bytes,
                            report.format,
                            gib(report.total_bytes),
                            t.elapsed()
                        );
                    }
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

/// A turn-table sidecar beside `hier`: `<hier>.<16 hex digits>.tt`.
fn is_turn_table_file(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tt"))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Peeks the 8-byte section-file magic without mapping the file.
fn peek_magic(path: &Path) -> Option<[u8; 8]> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 8];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

#[derive(Debug, PartialEq, Eq)]
struct WarmReport {
    total_bytes: usize,
    hier_bytes: usize,
    weights_bytes: usize,
    tt_v2_count: usize,
    tt_v2_hot_bytes: usize,
    format: &'static str,
}

/// Validates weights metadata under the same admissibility rules as `Pool`,
/// returning `(params, least_turn, turn_split, key_hash, key)` if usable.
fn check_weights_meta(meta: &serde_json::Value) -> Result<(cost::Params, bool, bool, String, serde_json::Value)> {
    let key = &meta["key"];
    let params: cost::Params = serde_json::from_value(key["params"].clone()).context("weights key has no parameters")?;
    let least_turn = key["least_turn"].as_bool().context("weights key has no least_turn")?;
    let opened = key["opened"].as_bool().context("weights key has no opened")?;
    let turn_split = match key.get("turn_split") {
        None | Some(serde_json::Value::Null) => false,
        Some(v) => v.as_bool().context("weights key has non-boolean turn_split")?,
    };
    anyhow::ensure!(!turn_split || least_turn, "turn_split set without least_turn");
    if !params.is_car() {
        anyhow::ensure!(opened, "customized with private streets closed");
        anyhow::ensure!(
            meta["rider_ends"]["rules"].as_u64() == Some(sidewinder_core::rider_ends::RULES),
            "customized under another private-street rule"
        );
    }
    anyhow::ensure!(!least_turn || params.nonnegative_turns(), "least turns folded in under a negative turn price");
    anyhow::ensure!(!(params.foot && least_turn), "least turns folded in for a walking profile");
    let car_knobs = if params.is_car() && least_turn {
        let k = sidewinder_core::car::Knobs::from_strict_json(&key["car_knobs"]).context("car least_turn weights key has invalid car_knobs")?;
        anyhow::ensure!(k.nonnegative(), "car least_turn weights file has negative or non-finite car_knobs");
        anyhow::ensure!(
            k == *sidewinder_core::car::knobs(),
            "car least_turn weights file was customized under different car_knobs"
        );
        Some(k)
    } else {
        anyhow::ensure!(
            key.get("car_knobs").is_none_or(|v| v.is_null()),
            "unexpected car_knobs on non-car or non-least_turn weights file"
        );
        None
    };
    let name = meta["profile"].as_str().unwrap_or_default().to_string();
    let decoded = weights::Profile {
        name,
        params: params.clone(),
        least_turn,
        turn_split,
        opened,
        car_knobs,
    };
    Ok((params, least_turn, turn_split, decoded.key_hash(), decoded.key()))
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
        && let Ok((_, _, _, hash, key)) = check_weights_meta(&loaded.meta)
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
    let mut best: Option<((f32, f32, bool, bool), weights::Loaded)> = None;
    for file in files {
        let Ok(loaded) = weights::load(&file, g, id, arcs) else {
            continue;
        };
        let Ok((params, least_turn, turn_split, hash, key)) = check_weights_meta(&loaded.meta) else {
            continue;
        };
        if hash == safer_hash && key == safer_key {
            return Ok(loaded);
        }
        if let Some(b) = cost::bound(&params, &safer, least_turn) {
            let better = best.as_ref().is_none_or(|(prev, _)| {
                b.0.total_cmp(&prev.0)
                    .then(b.1.total_cmp(&prev.1))
                    .then(prev.2.cmp(&turn_split))
                    .then(prev.3.cmp(&least_turn))
                    .is_lt()
            });
            if better {
                best = Some(((b.0, b.1, turn_split, least_turn), loaded));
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

/// Warm the graph's hierarchy and sidecars into the page cache:
/// - For `SWTTCH02` and `SWTTCH03` turn-table sidecars, warms ONLY the contiguous
///   4 KiB-aligned `hot_pin_ranges()` working set (`hot_ranks`, `hot_rank_pos`,
///   `block_off` prefix, `rec_rel` prefix including the final-record sentinel,
///   and `records[..hot_bytes]`) and skips `SWTTCH01` `.tt` files.
/// - Whenever usable `.w` profile weights exist (even alongside V2/V3 `.tt` files),
///   warms `.hier` `rank`/`up_first`/`up_head`/`parent` plus Safer's `.w` weights
///   so profiles without `.tt` and `ViaBanFallback` queries stay warm too.
/// - Only when a V2/V3-only region has zero usable `.w` weight sidecars does it
///   warm `.hier`'s `rank` section alone.
fn warm_hierarchy(path: &Path) -> Result<WarmReport> {
    let g = graph::load(path)?;
    let hier = hierarchy::path_for(path);
    let loaded = hierarchy::load(&hier, &g)?;
    let hier_id = loaded.id().to_string();
    let topo = Arc::new(loaded.hierarchy);

    let dir = match hier.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut tt_files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| format!("listing {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_turn_table_file(&hier, p))
        .collect();
    tt_files.sort();

    let mut tt_v1_count = 0usize;
    let mut tt_v2_count = 0usize;
    let mut tt_v3_count = 0usize;
    let mut tt_v2_hot_bytes = 0usize;
    let order = Arc::new(OnceLock::new());

    for file in tt_files {
        match peek_magic(&file) {
            Some(m) if &m == turn_table::MAGIC => {
                tt_v1_count += 1;
            }
            Some(m) if &m == turn_table::MAGIC_V2 || &m == turn_table::MAGIC_V3 => {
                let is_v3 = &m == turn_table::MAGIC_V3;
                match turn_table::load(&file, &g, &hier_id, Arc::clone(&topo), None, Arc::clone(&order)) {
                    Ok(loaded_tt) => {
                        if let Some(pin) = loaded_tt.table.hot_pin_ranges() {
                            for (_, slice) in pin.as_slices() {
                                tt_v2_hot_bytes += read_in(slice);
                            }
                            if is_v3 {
                                tt_v3_count += 1;
                            } else {
                                tt_v2_count += 1;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("warning: skipping {}: {e:#}", file.display());
                    }
                }
            }
            _ => {}
        }
    }

    let tt_hot_count = tt_v2_count + tt_v3_count;
    let picked_weights = load_weights_to_warm(&hier, &g, &hier_id, topo.n_arcs());
    let mut hier_bytes = 0usize;
    let mut weights_bytes = 0usize;
    let format = if tt_hot_count > 0 && tt_v1_count == 0 && picked_weights.is_err() {
        // Pure-V2/V3 region with no `.w` sidecars: only `.hier`'s `rank` section is needed.
        hier_bytes += read_in(topo.rank.as_bytes());
        match (tt_v2_count > 0, tt_v3_count > 0) {
            (true, false) => "SWTTCH02",
            (false, true) => "SWTTCH03",
            (true, true) => "SWTTCH02+SWTTCH03",
            (false, false) => unreachable!(),
        }
    } else {
        for slice in [topo.rank.as_bytes(), topo.up_first.as_bytes(), topo.up_head.as_bytes(), topo.parent.as_bytes()] {
            hier_bytes += read_in(slice);
        }
        if tt_hot_count > 0 {
            if let Ok(picked) = picked_weights {
                for w in [&picked.up, &picked.down] {
                    if let ArcWeights::U16(slice) = w {
                        weights_bytes += read_in(slice.as_bytes());
                    }
                }
            }
            match (tt_v2_count > 0, tt_v3_count > 0) {
                (true, false) => "SWHIER04+SWTTCH02",
                (false, true) => "SWHIER04+SWTTCH03",
                (true, true) => "SWHIER04+SWTTCH02+SWTTCH03",
                (false, false) => unreachable!(),
            }
        } else {
            let picked = picked_weights?;
            for w in [&picked.up, &picked.down] {
                if let ArcWeights::U16(slice) = w {
                    weights_bytes += read_in(slice.as_bytes());
                }
            }
            "SWHIER04"
        }
    };

    Ok(WarmReport {
        total_bytes: hier_bytes + weights_bytes + tt_v2_hot_bytes,
        hier_bytes,
        weights_bytes,
        tt_v2_count: tt_hot_count,
        tt_v2_hot_bytes,
        format,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, stamp_of};
    use sidewinder_core::test_support::Network;

    #[test]
    fn is_weights_file_excludes_turn_tables_and_other_sidecars() {
        let hier = Path::new("/data/region.swmap.hier");
        assert!(is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a.tt")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.partial")));
        assert!(!is_weights_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44g")));
        assert!(!is_weights_file(hier, Path::new("/data/other.swmap.hier.52555668fec1f44a")));

        assert!(is_turn_table_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a.tt")));
        assert!(!is_turn_table_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a")));
        assert!(!is_turn_table_file(hier, Path::new("/data/region.swmap.hier.52555668fec1f44a.tt.partial")));
        assert!(!is_turn_table_file(hier, Path::new("/data/other.swmap.hier.52555668fec1f44a.tt")));
    }

    #[test]
    fn warm_hierarchy_warms_swttch02_hot_pin_ranges_and_rank_only_on_no_down() {
        let side = 6u32;
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| [-900_000_000 + (i % side) as i32 * 4000, 380_000_000 + (i / side) as i32 * 4000])
            .collect();
        let mut net = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let v = y * side + x;
                if x + 1 < side {
                    net.edge(v, v + 1);
                }
                if y + 1 < side {
                    net.edge(v, v + side);
                }
            }
        }
        let g = net.build();
        let dir = std::env::temp_dir().join(format!("sw-pin-v2-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let graph_path = dir.join("town.swmap");
        graph::save(&g, &graph_path).unwrap();
        let g_loaded = graph::load(&graph_path).unwrap();

        let j = Junctions::of(&g_loaded);
        let ord = junction_order(&j, &OrderParams { leaf: 3, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let hier_path = hierarchy::path_for(&graph_path);
        // Write serving `--no-down` hierarchy (no down_*, no .w weights).
        h.write_serving(&hier_path, &json!({"graph": stamp_of(&g_loaded)})).unwrap();
        let hid = h.id();

        let mut expected_hot_bytes = 0usize;
        for name in ["direct", "safer"] {
            let p = Params::builtin(name, None).unwrap();
            let prof = turn_table::Profile::of(&g_loaded, name, &p).unwrap();
            let tt_path = turn_table::path_for(&hier_path, &prof);
            let opts = turn_table::StreamOptions {
                spill_parent: Some(&dir),
                existing_order: Some(&ord),
                format: turn_table::TtFormat::V2 { hot_min: 4 },
                ..Default::default()
            };
            turn_table::customize_to_file_with_options(&tt_path, &g_loaded, &h, &hid, &prof, &opts, &json!({}), &|| false)
                .unwrap()
                .unwrap();
            let loaded_tt = turn_table::load(&tt_path, &g_loaded, &hid, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
            let pin = loaded_tt.table.hot_pin_ranges().expect("V2 must expose hot_pin_ranges");
            let hc = loaded_tt.table.hot_count().unwrap();
            assert_eq!(pin.rec_rel.len(), (hc + 1).min(h.n_states()) * 4, "rec_rel must include final-hot sentinel");
            assert!(pin.total_bytes() > 0);
            expected_hot_bytes += pin.total_bytes();
        }

        let report = warm_hierarchy(&graph_path).unwrap();
        assert_eq!(report.format, "SWTTCH02");
        assert_eq!(report.tt_v2_count, 2);
        assert_eq!(report.tt_v2_hot_bytes, expected_hot_bytes);
        assert_eq!(report.hier_bytes, h.rank.len() * 4, "pure-V2 warm without .w must touch only .hier rank");
        assert_eq!(report.weights_bytes, 0);
        assert_eq!(report.total_bytes, report.hier_bytes + report.tt_v2_hot_bytes);

        // Now add a `.w` weights sidecar (and a malformed V2 `.tt` file that warns & skips)
        // on the same V2-only region: `warm_hierarchy` must warm BOTH the V2 hot prefixes
        // AND the `.w` / `.hier` fallback sections (`SWHIER04+SWTTCH02`)!
        let down = h.down();
        let p_safer = Params::builtin("safer", None).unwrap();
        let wp_safer = weights::Profile::of(&g_loaded, "safer", &p_safer);
        let wc_safer = weights::customize(&g_loaded, &h, &down, &wp_safer);
        weights::write(&weights::path_for(&hier_path, &wp_safer), &g_loaded, &hid, &wp_safer, &wc_safer, &json!({})).unwrap();
        std::fs::write(dir.join("town.swmap.hier.0000000000000000.tt"), turn_table::MAGIC_V2).unwrap();

        let report_both = warm_hierarchy(&graph_path).unwrap();
        let expected_hier_bytes = h.rank.as_bytes().len() + h.up_first.as_bytes().len() + h.up_head.as_bytes().len() + h.parent.as_bytes().len();
        assert_eq!(report_both.format, "SWHIER04+SWTTCH02");
        assert_eq!(report_both.tt_v2_count, 2);
        assert_eq!(report_both.tt_v2_hot_bytes, expected_hot_bytes);
        assert_eq!(report_both.hier_bytes, expected_hier_bytes);
        assert!(report_both.weights_bytes > 0, "must warm .w weights alongside V2 hot prefixes when .w exists");
        assert_eq!(
            report_both.total_bytes,
            report_both.hier_bytes + report_both.weights_bytes + report_both.tt_v2_hot_bytes
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_hierarchy_warms_swttch03_hot_pin_ranges_and_mixed_v2_v3() {
        let side = 6u32;
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| [-900_000_000 + (i % side) as i32 * 4000, 380_000_000 + (i / side) as i32 * 4000])
            .collect();
        let mut net = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let v = y * side + x;
                if x + 1 < side {
                    net.edge(v, v + 1);
                }
                if y + 1 < side {
                    net.edge(v, v + side);
                }
            }
        }
        let g = net.build();
        let dir = std::env::temp_dir().join(format!("sw-pin-v3-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let graph_path = dir.join("town.swmap");
        graph::save(&g, &graph_path).unwrap();
        let g_loaded = graph::load(&graph_path).unwrap();

        let j = Junctions::of(&g_loaded);
        let ord = junction_order(&j, &OrderParams { leaf: 3, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let hier_path = hierarchy::path_for(&graph_path);
        h.write_serving(&hier_path, &json!({"graph": stamp_of(&g_loaded)})).unwrap();
        let hid = h.id();

        // 1. Pure `--no-down` + `SWTTCH03` (`safer-parametric`): warms hot_pin_ranges + rank only.
        let p_safer = Params::builtin("safer", None).unwrap();
        let spec = turn_table::ParametricSpec::safer_default();
        let prof_v3 = turn_table::Profile::of_parametric(&g_loaded, "safer-parametric", &p_safer, spec.clone()).unwrap();
        let v3_path = turn_table::path_for(&hier_path, &prof_v3);
        let v3_opts = turn_table::StreamOptions {
            spill_parent: Some(&dir),
            existing_order: Some(&ord),
            format: turn_table::TtFormat::V3 { hot_min: 4, spec },
            ..Default::default()
        };
        turn_table::customize_to_file_with_options(&v3_path, &g_loaded, &h, &hid, &prof_v3, &v3_opts, &json!({}), &|| false)
            .unwrap()
            .unwrap();
        let loaded_v3 = turn_table::load(&v3_path, &g_loaded, &hid, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let v3_pin_bytes = loaded_v3.table.hot_pin_ranges().expect("V3 must expose hot_pin_ranges").total_bytes();
        assert!(v3_pin_bytes > 0);

        let rep_v3 = warm_hierarchy(&graph_path).unwrap();
        assert_eq!(rep_v3.format, "SWTTCH03");
        assert_eq!(rep_v3.tt_v2_count, 1);
        assert_eq!(rep_v3.tt_v2_hot_bytes, v3_pin_bytes);
        assert_eq!(rep_v3.hier_bytes, h.rank.len() * 4);
        assert_eq!(rep_v3.weights_bytes, 0);

        // 2. Add `SWTTCH02` (`direct`): mixed V2+V3 without `.w`.
        let p_direct = Params::builtin("direct", None).unwrap();
        let prof_v2 = turn_table::Profile::of(&g_loaded, "direct", &p_direct).unwrap();
        let v2_path = turn_table::path_for(&hier_path, &prof_v2);
        let v2_opts = turn_table::StreamOptions {
            spill_parent: Some(&dir),
            existing_order: Some(&ord),
            format: turn_table::TtFormat::V2 { hot_min: 4 },
            ..Default::default()
        };
        turn_table::customize_to_file_with_options(&v2_path, &g_loaded, &h, &hid, &prof_v2, &v2_opts, &json!({}), &|| false)
            .unwrap()
            .unwrap();
        let loaded_v2 = turn_table::load(&v2_path, &g_loaded, &hid, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let v2_pin_bytes = loaded_v2.table.hot_pin_ranges().expect("V2 must expose hot_pin_ranges").total_bytes();

        let rep_mix = warm_hierarchy(&graph_path).unwrap();
        assert_eq!(rep_mix.format, "SWTTCH02+SWTTCH03");
        assert_eq!(rep_mix.tt_v2_count, 2);
        assert_eq!(rep_mix.tt_v2_hot_bytes, v3_pin_bytes + v2_pin_bytes);
        assert_eq!(rep_mix.hier_bytes, h.rank.len() * 4);
        assert_eq!(rep_mix.weights_bytes, 0);

        // 3. Add `.w` weights (`safer`): warms V2+V3 hot prefixes AND `.hier` + `.w` fallback.
        let down = h.down();
        let wp_safer = weights::Profile::of(&g_loaded, "safer", &p_safer);
        let wc_safer = weights::customize(&g_loaded, &h, &down, &wp_safer);
        weights::write(&weights::path_for(&hier_path, &wp_safer), &g_loaded, &hid, &wp_safer, &wc_safer, &json!({})).unwrap();

        let rep_all = warm_hierarchy(&graph_path).unwrap();
        let expected_hier_bytes = h.rank.as_bytes().len() + h.up_first.as_bytes().len() + h.up_head.as_bytes().len() + h.parent.as_bytes().len();
        assert_eq!(rep_all.format, "SWHIER04+SWTTCH02+SWTTCH03");
        assert_eq!(rep_all.tt_v2_count, 2);
        assert_eq!(rep_all.tt_v2_hot_bytes, v3_pin_bytes + v2_pin_bytes);
        assert_eq!(rep_all.hier_bytes, expected_hier_bytes);
        assert!(rep_all.weights_bytes > 0);
        assert_eq!(rep_all.total_bytes, rep_all.hier_bytes + rep_all.weights_bytes + rep_all.tt_v2_hot_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_weights_meta_validates_turn_split_and_car_knobs() {
        let car = Params::builtin("car", None).unwrap();
        let active = *sidewinder_core::car::knobs();
        let diff = sidewinder_core::car::Knobs {
            signal_cluster_m: active.signal_cluster_m + 10.0,
            ..active
        };
        let neg = sidewinder_core::car::Knobs { give_way: -0.5, ..active };

        // Valid car least_turn + turn_split + matching car_knobs.
        let ok_meta = json!({
            "profile": "car",
            "key": {
                "params": car,
                "least_turn": true,
                "opened": false,
                "turn_split": true,
                "car_knobs": active,
            },
            "rider_ends": null,
        });
        let (_, lt, ts, _, _) = check_weights_meta(&ok_meta).unwrap();
        assert!(lt && ts);

        // Valid legacy car (least_turn: false, no turn_split, no car_knobs).
        let legacy_meta = json!({
            "profile": "car",
            "key": {
                "params": car,
                "least_turn": false,
                "opened": false,
            },
            "rider_ends": null,
        });
        let (_, lt, ts, _, _) = check_weights_meta(&legacy_meta).unwrap();
        assert!(!lt && !ts);

        // Missing / partial / unknown / mismatched / negative car_knobs,
        // turn_split without least_turn, and walking profiles with least_turn are rejected.
        let walk = Params::builtin("walk-direct", None).unwrap();
        let mut extra_knobs = serde_json::to_value(active).unwrap();
        extra_knobs["future_knob"] = json!(1.0);
        for bad in [
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": {}}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": {"signal": active.signal}}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": extra_knobs}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": diff}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": neg}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": false, "opened": false, "turn_split": true}}),
            json!({"profile": "car", "key": {"params": car, "least_turn": false, "opened": false, "car_knobs": active}}),
            json!({"profile": "walk-direct", "key": {"params": walk, "least_turn": true, "opened": true}, "rider_ends": {"rules": sidewinder_core::rider_ends::RULES}}),
            json!({"profile": "walk-direct", "key": {"params": walk, "least_turn": true, "opened": true, "turn_split": true}, "rider_ends": {"rules": sidewinder_core::rider_ends::RULES}}),
        ] {
            assert!(check_weights_meta(&bad).is_err(), "expected error for {bad}");
        }
    }
}
