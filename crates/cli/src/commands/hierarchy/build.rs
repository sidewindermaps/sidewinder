//! `sidewinder hierarchy`: builds the contraction hierarchy for long trips
//! and customized profile weights, printing timing and memory statistics.
//!
//! By default builds the node-based hierarchy (`<graph>.hier`) and customizes
//! each profile passed to `--customize` (`<graph>.hier.<key hash>`). With
//! `--expanded`, measures a turn-expanded hierarchy without writing files.
use anyhow::{Context, Result};
use serde_json::json;
use sidewinder_core::hierarchy::{self, Hierarchy, Junctions, Lift, OrderParams, Union, customize, distance, reuse, turn_table, weights};
use sidewinder_core::{cost, graph};
use std::path::PathBuf;
use std::time::Instant;

/// The parameters a pool name is customized for: a built-in (`safer`), or
/// a built-in at another distance influence (`safer-at-1600`: a rung of
/// its detour cap's retries, `plan::DETOUR_STEPS`, whose retries between
/// it and the built-in blend the two).
fn pool_params(name: &str) -> Result<cost::Params> {
    if let Some((base, influence)) = name.split_once("-at-") {
        let influence: f32 = influence.parse().with_context(|| format!("{name}: a distance influence after -at-"))?;
        anyhow::ensure!(influence.is_finite() && influence > 0.0, "{name}: a distance influence over 0");
        return Ok(cost::Params {
            distance_influence: influence,
            ..cost::Params::builtin(base, None)?
        });
    }
    cost::Params::builtin(name, None)
}

/// Whether a `--turn-tables` profile name requests a parametric `SWTTCH03` sidecar.
pub(crate) fn is_parametric_tt_name(name: &str) -> bool {
    name.ends_with("-parametric") || name.contains("-range-")
}

/// Parses one `--turn-tables` entry into `(name, base_params, optional_parametric_spec)`.
///
/// Supports:
/// - `<base>-parametric` (`safer-parametric` -> [`turn_table::ParametricSpec::safer_default`],
///   other non-car built-ins -> `[min(base_d, 200).max(1), 6400]`),
/// - `<base>-range-<dmin>-<dmax>` (`0 < dmin < dmax`),
/// - scalar profile names via [`pool_params`] (`safer`, `direct`, `safer-at-800`, etc.).
fn parse_tt_spec(name: &str) -> Result<(String, cost::Params, Option<turn_table::ParametricSpec>)> {
    if let Some(base) = name.strip_suffix("-parametric") {
        let base_params = cost::Params::builtin(base, None)?;
        let spec = if base == "safer" || base == "calm" {
            turn_table::ParametricSpec::safer_default()
        } else {
            let d_min = base_params.distance_influence.clamp(1.0, 200.0);
            turn_table::ParametricSpec::for_range(&base_params, d_min, 6400.0)?
        };
        return Ok((name.to_string(), base_params, Some(spec)));
    }
    if let Some((base, range)) = name.split_once("-range-") {
        let mut parts = range.split('-');
        let (Some(lo_s), Some(hi_s), None) = (parts.next(), parts.next(), parts.next()) else {
            anyhow::bail!("{name}: expected <base>-range-<dmin>-<dmax>");
        };
        let d_min: f32 = lo_s.parse().with_context(|| format!("{name}: invalid dmin '{lo_s}'"))?;
        let d_max: f32 = hi_s.parse().with_context(|| format!("{name}: invalid dmax '{hi_s}'"))?;
        anyhow::ensure!(
            d_min.is_finite() && d_max.is_finite() && d_min > 0.0 && d_min < d_max,
            "{name}: parametric range requires finite 0 < dmin < dmax (got {d_min}..{d_max})"
        );
        let base_params = cost::Params::builtin(base, None)?;
        let spec = turn_table::ParametricSpec::for_range(&base_params, d_min, d_max)?;
        return Ok((name.to_string(), base_params, Some(spec)));
    }
    Ok((name.to_string(), pool_params(name)?, None))
}

pub struct Args {
    pub graph: PathBuf,
    pub out: Option<PathBuf>,
    pub dry_run: bool,
    pub no_down: bool,
    pub customize: Vec<String>,
    pub turn_tables: Vec<String>,
    pub tt_format: u8,
    pub tt_hot_min: u32,
    pub distance: bool,
    pub distance_scope: Option<String>,
    pub perfect_prune_tt: bool,
    pub from_hier: Option<PathBuf>,
    pub prune_dominated: bool,
    pub leaf: usize,
    pub balance: f64,
    pub threads: Option<usize>,
    pub order_file: Option<PathBuf>,
    pub fresh_order: bool,
    pub order_rules: reuse::Rules,
    pub expanded: bool,
    pub lift: String,
    pub collapse: bool,
    pub within: Option<String>,
}

/// Peak resident set size of this process in bytes.
pub fn peak_rss() -> u64 {
    sidewinder_core::memory::peak_rss_bytes()
}

/// Lower triangles: the work a customization does, a pair of upward
/// neighbours of each place.
fn triangles(h: &Hierarchy) -> u64 {
    (0..h.n_states() as u32)
        .map(|x| {
            let d = h.up(x).len() as u64;
            d * d.saturating_sub(1) / 2
        })
        .sum()
}

/// FNV-1a over the codes: equal weights files have equal hashes.
fn codes_hash(up: &[u16], down: &[u16]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &c in up.iter().chain(down) {
        hash = (hash ^ u64::from(c)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub fn run(a: Args) -> Result<()> {
    if a.expanded {
        anyhow::ensure!(!a.no_down, "--no-down writes the junction hierarchy: drop --expanded");
        anyhow::ensure!(
            !a.distance && a.distance_scope.is_none(),
            "--distance goes with the junction hierarchy: drop --expanded"
        );
        return expanded(a);
    }
    let summary = run_junction(a)?;
    println!("{summary}");
    Ok(())
}

/// Build the junction hierarchy and customized profile sidecars without printing
/// the JSON summary to stdout (used by `demo` and `build-region`).
pub(crate) fn run_quiet(a: Args) -> Result<serde_json::Value> {
    run_junction(a)
}

fn run_junction(a: Args) -> Result<serde_json::Value> {
    anyhow::ensure!(
        a.within.is_none() && !a.collapse,
        "--within and --collapse measure the turn-expanded hierarchy: add --expanded"
    );
    anyhow::ensure!(a.tt_hot_min >= 1, "--tt-hot-min must be at least 1");
    let scalar_tt_format = match a.tt_format {
        1 => turn_table::TtFormat::V1,
        2 | 3 => turn_table::TtFormat::V2 { hot_min: a.tt_hot_min },
        other => anyhow::bail!("--tt-format must be 1, 2, or 3, got {other}"),
    };
    let profiles: Vec<(String, cost::Params)> = a.customize.iter().map(|name| Ok((name.clone(), pool_params(name)?))).collect::<Result<_>>()?;
    let tt_profiles: Vec<(String, cost::Params, Option<turn_table::ParametricSpec>)> =
        a.turn_tables.iter().map(|name| parse_tt_spec(name)).collect::<Result<_>>()?;
    for (name, _, spec) in &tt_profiles {
        anyhow::ensure!(
            !(spec.is_some() && a.tt_format == 1),
            "parametric turn-table profile '{name}' requires --tt-format 2 or 3 (not --tt-format 1 / SWTTCH01)"
        );
    }
    let needs_v1_down = tt_profiles.iter().any(|(_, _, spec)| spec.is_none()) && scalar_tt_format == turn_table::TtFormat::V1;
    anyhow::ensure!(
        !(a.no_down && needs_v1_down),
        "--no-down cannot be combined with --turn-tables for --tt-format 1 (SWTTCH01 turn-table sidecars require downward topology in .hier; use --tt-format 2 or 3)"
    );
    anyhow::ensure!(
        !(a.no_down && a.from_hier.is_some()),
        "--no-down cannot be combined with --from-hier (--from-hier reuses an existing .hier without rewriting it)"
    );
    let t0 = Instant::now();
    let p = OrderParams {
        leaf: a.leaf,
        balance: a.balance,
        ..OrderParams::default()
    };
    let dist_scope = match &a.distance_scope {
        Some(s) => {
            anyhow::ensure!(a.distance, "--distance-scope goes with --distance");
            distance::Scope::parse(s)?
        }
        None => distance::Scope::DEFAULT,
    };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(a.threads.unwrap_or(0)).build()?;
    let threads = pool.current_num_threads();
    let g = graph::load(&a.graph)?;
    let j = Junctions::of(&g);
    anyhow::ensure!(a.order_file.is_some() || !a.fresh_order, "--fresh-order goes with --order-file");
    let (h, order, id, has_down, order_s, contract_s, down_s, write_s, file_bytes, made_report, saved, out) = if let Some(ref existing) = a.from_hier {
        let loaded = hierarchy::load(existing, &g)?;
        let has_down = loaded.has_down();
        anyhow::ensure!(
            !needs_v1_down || has_down,
            "{}: hierarchy has no downward topology; rebuild without --no-down before building --turn-tables (or pass --tt-format 2 or 3)",
            existing.display()
        );
        let id = loaded.id().to_string();
        let out = a.out.clone().unwrap_or_else(|| existing.clone());
        (
            loaded.hierarchy,
            None,
            id,
            has_down,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
            json!({"loaded_from": existing.display().to_string()}),
            serde_json::Value::Null,
            out,
        )
    } else {
        let built_at = g.meta()["built_at_unix"].as_i64();
        let saved = reuse::load(a.order_file.as_deref(), a.fresh_order);
        let made = pool.install(|| reuse::ordered(&j, g.node_osm, built_at, saved, &a.order_rules, &p))?;
        let (order_s, contract_s) = (made.order_s, made.contract_s);
        let r = &made.report;
        if made.reused {
            eprintln!(
                "hierarchy: order reused (build {} since the fresh one, {:.1} days old): {} junctions known, {} new in {} pieces ({} joining cells), {} moved up, {} gone; {:+.2}% arcs a junction, tree {:+.2}% deeper than fresh; in {order_s:.1} s on {threads} threads",
                made.reuses,
                r["age_days"].as_f64().unwrap_or(0.0),
                r["known"],
                r["new"],
                r["new_pieces"],
                r["joining_pieces"],
                r["moved"],
                r["dropped"],
                r["over_fresh"]["arcs_per_junction"].as_f64().unwrap_or(0.0) * 100.0,
                r["over_fresh"]["depth"].as_f64().unwrap_or(0.0) * 100.0,
            );
        } else {
            eprintln!(
                "hierarchy: order fresh ({}): {} junctions in {order_s:.1} s on {threads} threads",
                r["reason"].as_str().unwrap_or_default(),
                made.order.len()
            );
        }
        let has_down = !a.no_down;
        let depth = made.hierarchy.depth();
        let id = made.hierarchy.id();
        let out = a.out.clone().unwrap_or_else(|| hierarchy::path_for(&a.graph));
        let meta = json!({
            "graph": hierarchy::stamp_of(&g),
            "order": p.junction_meta(),
            "tree_depth": {"max": depth.0, "mean": depth.1},
            "seconds": {"order": order_s, "contract": contract_s},
            "order_made": {"reused": made.reused, "reuses": made.reuses, "fresh": made.fresh},
            "threads": threads,
            "version": env!("CARGO_PKG_VERSION"),
        });
        let (down_s, file_bytes, write_s) = if a.no_down {
            let t = Instant::now();
            let file_bytes = if a.dry_run {
                None
            } else {
                let size = made.hierarchy.write_serving(&out, &meta)?;
                eprintln!("hierarchy: wrote {} ({:.1} MB, serving/--no-down)", out.display(), size as f64 / 1e6);
                Some(size)
            };
            let write_s = t.elapsed().as_secs_f64();
            (0.0, file_bytes, write_s)
        } else {
            let t = Instant::now();
            let d = made.hierarchy.down();
            let down_s = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let file_bytes = if a.dry_run {
                None
            } else {
                let size = made.hierarchy.write_with_down(&d, &out, &meta)?;
                eprintln!("hierarchy: wrote {} ({:.1} MB)", out.display(), size as f64 / 1e6);
                Some(size)
            };
            let write_s = t.elapsed().as_secs_f64();
            drop(d);
            (down_s, file_bytes, write_s)
        };
        // The order, for the next build to start from. Losing it only costs the
        // next build a fresh order, so a failure here warns and goes on.
        let saved = match (&a.order_file, a.dry_run) {
            (Some(path), false) => match reuse::write(path, g.node_osm, &made.order, &made.hierarchy.parent, &p, &made.fresh, made.reuses) {
                Ok(bytes) => {
                    eprintln!("hierarchy: order saved to {} ({:.1} MB)", path.display(), bytes as f64 / 1e6);
                    json!({"file": path.display().to_string(), "bytes": bytes})
                }
                Err(e) => {
                    eprintln!("hierarchy: warning: order not saved to {}: {e:#}; the next build orders afresh", path.display());
                    json!({"file": path.display().to_string(), "error": format!("{e:#}")})
                }
            },
            _ => serde_json::Value::Null,
        };
        (
            made.hierarchy,
            Some(made.order),
            id,
            has_down,
            order_s,
            contract_s,
            down_s,
            write_s,
            file_bytes,
            made.report,
            saved,
            out,
        )
    };
    let h = &h;
    let (n, arcs) = (h.n_states(), h.n_arcs());
    let depth = h.depth();
    let prep = if !profiles.is_empty() || !tt_profiles.is_empty() || a.distance {
        Some(match order {
            Some(order) => customize::TopologyPrep::with_order(h, order),
            None => customize::TopologyPrep::new(h),
        })
    } else {
        drop(order);
        None
    };
    let levels = match &prep {
        Some(prep) => prep.n_levels(),
        None => customize::levels(h).0.len() - 1,
    };
    let lower_triangles = triangles(h);
    eprintln!(
        "hierarchy: {arcs} arcs ({:.2} a junction), tree depth {} (mean {:.0}), {levels} levels, {lower_triangles} lower triangles, in {contract_s:.2} s",
        arcs as f64 / n as f64,
        depth.0,
        depth.1
    );
    let mut pool_out = Vec::new();
    for (name, params) in &profiles {
        let profile = weights::Profile::of(&g, name, params);
        let prep = prep.as_ref().expect("prep initialized for profiles");
        let c = pool
            .install(|| weights::customize_basic_with_prep(&g, h, &profile, a.prune_dominated, prep, &|| false))
            .expect("never stopped");
        let path = weights::path_for(&out, &profile);
        let t = Instant::now();
        let bytes = if a.dry_run {
            None
        } else {
            let meta = json!({
                "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2]},
                "threads": threads,
                "version": env!("CARGO_PKG_VERSION"),
            });
            Some(weights::write(&path, &g, &id, &profile, &c, &meta)?)
        };
        let write_s = t.elapsed().as_secs_f64();
        let directions = 2.0 * arcs as f64;
        eprintln!(
            "hierarchy: {name} customized (least turn {}, turn split {}, opened {}): weights {:.2} s, triangles {:.2} s, rounding {:.2} s, write {write_s:.2} s; {:.4}% saturated, {:.2}% no way ({:.2}% pruned){}",
            profile.least_turn,
            profile.turn_split,
            profile.opened,
            c.seconds[0],
            c.seconds[1],
            c.seconds[2],
            c.counts.saturated as f64 / directions * 100.0,
            c.counts.none as f64 / directions * 100.0,
            c.counts.pruned as f64 / directions * 100.0,
            bytes.map_or(String::new(), |b| format!("; wrote {} ({:.1} MB)", path.display(), b as f64 / 1e6)),
        );
        pool_out.push(json!({
            "profile": name,
            "key_hash": profile.key_hash(),
            "least_turn": profile.least_turn,
            "turn_split": profile.turn_split,
            "opened": profile.opened,
            "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2], "write": write_s},
            "file": bytes.map(|_| path.display().to_string()),
            "file_bytes": bytes,
            "counts": c.counts,
            "saturated_share": c.counts.saturated as f64 / directions,
            "no_way_share": c.counts.none as f64 / directions,
            "codes_hash": codes_hash(&c.up, &c.down),
        }));
    }
    let mut tt_out = Vec::new();
    for (name, params, param_spec) in &tt_profiles {
        let (profile, this_format) = match param_spec {
            Some(spec) => {
                let profile = turn_table::Profile::of_parametric(&g, name, params, spec.clone())?;
                (
                    profile,
                    turn_table::TtFormat::V3 {
                        hot_min: a.tt_hot_min,
                        spec: spec.clone(),
                    },
                )
            }
            None => {
                let Some(profile) = turn_table::Profile::of(&g, name, params) else {
                    anyhow::bail!("{name}: cannot build a fixed turn-table CCH for this profile");
                };
                (profile, scalar_tt_format.clone())
            }
        };
        let prep = prep.as_ref().expect("prep initialized for turn-table profiles");
        let path = turn_table::path_for(&out, &profile);
        let spill_parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
        let (report, bytes) = if a.dry_run {
            let report = pool
                .install(|| {
                    turn_table::customize::customize_dry_run_with_prep_format(
                        &g,
                        h,
                        &profile,
                        a.perfect_prune_tt,
                        this_format.clone(),
                        prep,
                        spill_parent,
                        &|| false,
                    )
                })?
                .expect("never stopped");
            (report, None)
        } else {
            let meta = json!({
                "perfect_pruned": a.perfect_prune_tt,
                "threads": threads,
                "version": env!("CARGO_PKG_VERSION"),
            });
            let report = pool
                .install(|| {
                    turn_table::customize::customize_to_file_with_prep_format(
                        &path,
                        &g,
                        h,
                        &id,
                        &profile,
                        a.perfect_prune_tt,
                        this_format.clone(),
                        prep,
                        &meta,
                        Some(spill_parent),
                        &|| false,
                    )
                })?
                .expect("never stopped");
            let file_bytes = report.file_bytes;
            (report, Some(file_bytes))
        };
        let dirs = 2.0 * arcs as f64;
        let total_entries = report.counts.up_entries + report.counts.down_entries;
        let hot_note = if report.format >= 2 {
            let seg_note = if report.format == 3 {
                format!(
                    ", segs {}u/{}d/{}l",
                    report.counts.up_segments, report.counts.down_segments, report.counts.loop_segments
                )
            } else {
                String::new()
            };
            format!(", hot {} ({:.1} MB){seg_note}", report.hot_count, report.hot_bytes as f64 / 1e6)
        } else {
            String::new()
        };
        eprintln!(
            "turn-table: {name} customized (v{}, perfect {}): weights {:.2} s, bottom-up {:.2} s, perfect {:.2} s, pack+write {:.2} s; {:.2} entries/dir ({:.1}% empty, {:.1}% single, {:.1}% multi), {} loop nodes ({} entries){hot_note}, peak spill {:.1} MB, peak RSS {:.0} MB{}",
            report.format,
            a.perfect_prune_tt,
            report.seconds[0],
            report.seconds[1],
            report.seconds[2],
            report.seconds[3],
            total_entries as f64 / dirs,
            report.counts.empty_dirs as f64 / dirs * 100.0,
            report.counts.single_dirs as f64 / dirs * 100.0,
            report.counts.multi_dirs as f64 / dirs * 100.0,
            report.counts.loop_nodes,
            report.counts.loop_entries,
            report.peak_spill_bytes as f64 / 1e6,
            peak_rss() as f64 / 1e6,
            bytes.map_or(String::new(), |b| format!("; wrote {} ({:.1} MB)", path.display(), b as f64 / 1e6)),
        );
        let mut entry = json!({
            "profile": name,
            "key_hash": profile.key_hash(),
            "format": report.format,
            "perfect_pruned": a.perfect_prune_tt,
            "seconds": {
                "weights": report.seconds[0],
                "bottom_up": report.seconds[1],
                "perfect": report.seconds[2],
                "pack": report.seconds[3],
                "write": 0.0,
            },
            "file": bytes.map(|_| path.display().to_string()),
            "file_bytes": bytes,
            "counts": report.counts,
            "entries_per_dir": total_entries as f64 / dirs,
            "peak_spill_bytes": report.peak_spill_bytes,
            "peak_rss_bytes": peak_rss(),
        });
        if report.format >= 2 {
            entry["hot_min"] = json!(a.tt_hot_min);
            entry["hot_count"] = json!(report.hot_count);
            entry["hot_raw_bytes"] = json!(report.hot_raw_bytes);
            entry["hot_bytes"] = json!(report.hot_bytes);
        }
        if report.format == 3 {
            entry["parametric"] = json!(param_spec);
            entry["up_segments"] = json!(report.counts.up_segments);
            entry["down_segments"] = json!(report.counts.down_segments);
            entry["loop_segments"] = json!(report.counts.loop_segments);
        }
        tt_out.push(entry);
    }
    let distance_out = if a.distance {
        let prep = prep.as_ref().expect("prep initialized for distance");
        let c = pool
            .install(|| distance::customize_basic_with_prep(&g, h, prep, dist_scope, &|| false))
            .expect("never stopped");
        let path = distance::path_for(&out);
        let t = Instant::now();
        let bytes = if a.dry_run {
            None
        } else {
            let meta = json!({
                "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2]},
                "threads": threads,
                "version": env!("CARGO_PKG_VERSION"),
            });
            Some(distance::write(&path, &g, &id, &c, &meta)?)
        };
        let write_s = t.elapsed().as_secs_f64();
        eprintln!(
            "hierarchy: distance customized (scope {}): weights {:.2} s, triangles {:.2} s, rounding {:.2} s, write {write_s:.2} s; {} excluded stretches, {:.4}% saturated, {:.2}% no way{}",
            c.scope.as_str(),
            c.seconds[0],
            c.seconds[1],
            c.seconds[2],
            c.counts.excluded_stretches,
            c.counts.saturated as f64 / arcs.max(1) as f64 * 100.0,
            c.counts.none as f64 / arcs.max(1) as f64 * 100.0,
            bytes.map_or(String::new(), |b| format!("; wrote {} ({:.1} MB)", path.display(), b as f64 / 1e6)),
        );
        json!({
            "file": bytes.map(|_| path.display().to_string()),
            "file_bytes": bytes,
            "scope": c.scope.as_str(),
            "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2], "write": write_s},
            "counts": c.counts,
        })
    } else {
        serde_json::Value::Null
    };
    let summary = json!({
        "graph": a.graph.display().to_string(),
        "junctions": n,
        "stretches": g.n_edges(),
        "order": p.junction_meta(),
        "order_made": made_report,
        "order_saved": saved,
        "threads": threads,
        "hierarchy": {
            "id": id,
            "has_down": has_down,
            "arcs": arcs,
            "arcs_per_junction": arcs as f64 / n as f64,
            "tree_depth": {"max": depth.0, "mean": depth.1},
            "levels": levels,
            "lower_triangles": lower_triangles,
            // What a query reads (rank, upward arcs, parent), and the
            // downward lists customization reads, as the file lays them out.
            "bytes": {
                "query": 12 * n as u64 + 4 * arcs as u64,
                "down": if has_down { 4 * n as u64 + 8 * arcs as u64 } else { 0 },
            },
            "file_bytes": file_bytes,
        },
        "seconds": {"order": order_s, "contract": contract_s, "down": down_s, "write": write_s, "total": t0.elapsed().as_secs_f64()},
        "pool": pool_out,
        "turn_tables": tt_out,
        "distance": distance_out,
        "peak_rss_bytes": peak_rss(),
    });
    Ok(summary)
}

/// What one turn-expanded hierarchy came to.
struct Measured {
    states: usize,
    transitions: usize,
    original: usize,
    arcs: usize,
    depth: (u32, f64),
    max_up: usize,
    roots: usize,
    order_s: f64,
    contract_s: f64,
    usable: usize,
    up_arcs: usize,
    down_arcs: usize,
    triangles: u64,
    directions_s: f64,
}

fn measure(u: &Union, p: &OrderParams, pool: &rayon::ThreadPool) -> Result<(Hierarchy, Measured)> {
    let t = Instant::now();
    let order = pool.install(|| hierarchy::order(u, p));
    let order_s = t.elapsed().as_secs_f64();
    eprintln!("hierarchy: ordered {} states in {order_s:.1} s", order.len());
    let t = Instant::now();
    let h = hierarchy::contract(u, &order)?;
    let contract_s = t.elapsed().as_secs_f64();
    drop(order);
    let t = Instant::now();
    let (up, down, triangles) = h.directions(u);
    let directions_s = t.elapsed().as_secs_f64();
    let up_arcs = up.iter().filter(|&&b| b).count();
    let down_arcs = down.iter().filter(|&&b| b).count();
    let usable = up.iter().zip(&down).filter(|(a, b)| **a || **b).count();
    drop((up, down));
    eprintln!(
        "hierarchy: {usable} arcs can carry a path ({up_arcs} up, {down_arcs} down), alpha {:.3}; {triangles} lower triangles; in {directions_s:.1} s",
        usable as f64 / h.n_states() as f64
    );
    let depth = h.depth();
    let max_up = (0..h.n_states()).map(|x| h.up(x as u32).len()).max().unwrap_or(0);
    let roots = h.parent.iter().filter(|&&p| p == graph::NONE).count();
    let m = Measured {
        states: h.n_states(),
        transitions: u.n_transitions(),
        original: h.original_arcs,
        arcs: h.n_arcs(),
        depth,
        max_up,
        roots,
        order_s,
        contract_s,
        usable,
        up_arcs,
        down_arcs,
        triangles,
        directions_s,
    };
    eprintln!(
        "hierarchy: {} arcs ({} transitions as {} pairs, {} fill) in {contract_s:.1} s: alpha {:.3}, tree depth {} (mean {:.0})",
        m.arcs,
        m.transitions,
        m.original,
        m.arcs - m.original,
        m.arcs as f64 / m.states as f64,
        depth.0,
        depth.1
    );
    Ok((h, m))
}

fn report(m: &Measured) -> serde_json::Value {
    json!({
        "states": m.states,
        "transitions": m.transitions,
        "transition_pairs": m.original,
        "arcs": m.arcs,
        "fill": m.arcs - m.original,
        "alpha": m.arcs as f64 / m.states as f64,
        "tree_depth": {"max": m.depth.0, "mean": m.depth.1},
        "max_up_degree": m.max_up,
        "roots": m.roots,
        "order_s": m.order_s,
        "contract_s": m.contract_s,
        // The design's formula: rank, up and down CSRs, parent.
        "bytes_16s_12a": 16 * m.states as u64 + 12 * m.arcs as u64,
        // Arcs that can carry a path one way or both, for some metric.
        "directed": {
            "arcs": m.usable,
            "alpha": m.usable as f64 / m.states as f64,
            "up": m.up_arcs,
            "down": m.down_arcs,
            "seconds": m.directions_s,
        },
        "lower_triangles": m.triangles,
    })
}

/// Milestone 1's measurement: the turn-expanded hierarchy (every direction
/// a state, the via clones, every mode's transitions), measured and never
/// written.
fn expanded(a: Args) -> Result<()> {
    let t0 = Instant::now();
    let lift = Lift::parse(&a.lift).context("--lift is stretch or junction")?;
    anyhow::ensure!(
        a.customize.is_empty() && !a.distance,
        "--customize and --distance customize the junction hierarchy: drop --expanded"
    );
    let p = OrderParams {
        lift,
        leaf: a.leaf,
        balance: a.balance,
    };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(a.threads.unwrap_or(0)).build()?;
    let g = graph::load(&a.graph)?;
    let t = Instant::now();
    let u = Union::from_graph(&g)?;
    let u = match &a.within {
        None => u,
        Some(b) => {
            let b: Vec<f64> = b
                .split(',')
                .map(|x| x.trim().parse())
                .collect::<Result<_, _>>()
                .context("--within is west,south,east,north")?;
            anyhow::ensure!(b.len() == 4, "--within is west,south,east,north");
            let bbox = [0, 1, 2, 3].map(|i| (b[i] * 1e7).round() as i32);
            u.within(bbox)
        }
    };
    let union_s = t.elapsed().as_secs_f64();
    // Junction degrees: the transitions grow as their squares.
    let (mut d1, mut d2, mut d3, mut sum, mut squares) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for v in 0..u.n_junctions() as u32 {
        let d = u.out_arcs(v).len() as u64;
        match d {
            1 => d1 += 1,
            2 => d2 += 1,
            0 => {}
            _ => d3 += 1,
        }
        sum += d;
        squares += d * d;
    }
    eprintln!(
        "hierarchy: {} junctions ({d1} of degree 1, {d2} of 2, {d3} of 3 or more), {} stretches, {} states ({} bike and {} car clones), {} transitions, in {union_s:.1} s",
        u.n_junctions(),
        u.n_stretches(),
        u.n_states(),
        u.bike_clones,
        u.clone_of.len() - u.bike_clones,
        u.n_transitions()
    );
    let (h, m) = measure(&u, &p, &pool)?;
    // The same junction order on the junction graph without turns: a
    // calibration of the dissection. Only the junction lift has one.
    let node_based = if lift == Lift::Junction {
        let mut by_rank = vec![0u32; h.n_states()];
        for (x, &r) in h.rank.iter().enumerate() {
            by_rank[r as usize] = x as u32;
        }
        let nb = hierarchy::junction_hierarchy(&u.junctions(), &hierarchy::junctions_of_states(&u, &by_rank))?;
        let node_based = json!({
            "junctions": nb.n_states(),
            "stretch_pairs": nb.original_arcs,
            "arcs": nb.n_arcs(),
            "arcs_per_junction": nb.n_arcs() as f64 / nb.n_states() as f64,
            "tree_depth": nb.depth().0,
        });
        eprintln!("hierarchy: node-based on the same junction order: {node_based}");
        node_based
    } else {
        serde_json::Value::Null
    };
    drop(h);
    let peak_main = peak_rss();
    let mut summary = json!({
        "graph": a.graph.display().to_string(),
        "junctions": u.n_junctions(),
        "stretches": u.n_stretches(),
        "degree": {"1": d1, "2": d2, "3+": d3, "mean": sum as f64 / u.n_junctions() as f64, "weighted_mean": squares as f64 / sum as f64},
        "clones": {"bike": u.bike_clones, "car": u.clone_of.len() - u.bike_clones},
        "order": p.meta(),
        "threads": pool.current_num_threads(),
        "within": a.within,
        "hierarchy": report(&m),
        "node_based": node_based,
        "seconds": {"union": union_s, "order": m.order_s, "contract": m.contract_s},
        "peak_rss_bytes": peak_main,
    });
    if a.collapse {
        let t = Instant::now();
        let c = u.collapsed()?;
        eprintln!(
            "hierarchy, degree-2 chains collapsed: {} junctions, {} stretches, {} states, in {:.1} s",
            c.n_junctions(),
            c.n_stretches(),
            c.n_states(),
            t.elapsed().as_secs_f64()
        );
        let (_, cm) = measure(&c, &p, &pool)?;
        let before = 16 * m.states as u64 + 12 * m.arcs as u64;
        let after = 16 * cm.states as u64 + 12 * cm.arcs as u64;
        summary["collapsed"] = json!({
            "junctions": c.n_junctions(),
            "stretches": c.n_stretches(),
            "hierarchy": report(&cm),
            "saves": {
                "states": 1.0 - cm.states as f64 / m.states as f64,
                "arcs": 1.0 - cm.arcs as f64 / m.arcs as f64,
                "bytes": 1.0 - after as f64 / before as f64,
            },
        });
    }
    summary["seconds"]["total"] = json!(t0.elapsed().as_secs_f64());
    summary["peak_rss_bytes_with_collapse"] = json!(peak_rss());
    println!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn fixture(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sidewinder-hier-build-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let extract = sidewinder_build::osm::Extract::read(&pbf, &dir).unwrap();
        let (g, _) = sidewinder_build::build(extract, None).unwrap();
        let map_path = dir.join("map.swmap");
        graph::save(&g, &map_path).unwrap();
        (dir, map_path)
    }

    fn base_args(graph: &Path) -> Args {
        Args {
            graph: graph.to_path_buf(),
            out: None,
            dry_run: false,
            no_down: false,
            customize: Vec::new(),
            turn_tables: Vec::new(),
            tt_format: 1,
            tt_hot_min: turn_table::DEFAULT_HOT_MIN,
            perfect_prune_tt: true,
            distance: false,
            distance_scope: None,
            from_hier: None,
            prune_dominated: false,
            leaf: 256,
            balance: 0.25,
            threads: Some(1),
            order_file: None,
            fresh_order: false,
            order_rules: reuse::Rules::default(),
            expanded: false,
            lift: "stretch".to_string(),
            collapse: false,
            within: None,
        }
    }

    #[test]
    fn no_down_flag_combinations_and_from_hier_behaviour() {
        let (dir, map_path) = fixture("no-down");

        // 1. --no-down + --turn-tables fails fast.
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.turn_tables = vec!["safer".into()];
        let err = run(a).unwrap_err().to_string();
        assert!(err.contains("--no-down") && err.contains("--turn-tables"), "{err}");

        // 2. --no-down + --from-hier fails fast.
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.from_hier = Some(dir.join("any.hier"));
        let err = run(a).unwrap_err().to_string();
        assert!(err.contains("--no-down") && err.contains("--from-hier"), "{err}");

        // 3. --no-down + --expanded fails fast.
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.expanded = true;
        let err = run(a).unwrap_err().to_string();
        assert!(err.contains("--no-down") && err.contains("--expanded"), "{err}");

        // 4. --no-down without --customize writes 6-section serving .hier with has_down=false and skips down build.
        let bare_hier = dir.join("bare.hier");
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.out = Some(bare_hier.clone());
        let bare_summary = run_junction(a).unwrap();
        assert_eq!(bare_summary["hierarchy"]["has_down"], json!(false));
        assert_eq!(bare_summary["hierarchy"]["bytes"]["down"], json!(0));
        assert!(bare_summary["hierarchy"]["bytes"]["query"].as_u64().unwrap() > 0);
        assert_eq!(bare_summary["seconds"]["down"], json!(0.0));
        let g = graph::load(&map_path).unwrap();
        let l_bare = hierarchy::load(&bare_hier, &g).unwrap();
        assert!(!l_bare.has_down());
        assert_eq!(l_bare.meta["has_down"], json!(false));

        // 5. --from-hier on stripped .hier with --turn-tables fails fast.
        let mut a = base_args(&map_path);
        a.from_hier = Some(bare_hier.clone());
        a.turn_tables = vec!["safer".into()];
        let err = run(a).unwrap_err().to_string();
        assert!(err.contains("no downward topology") && err.contains("--no-down"), "{err}");

        // 5b. --from-hier + --dry-run on stripped .hier succeeds without writing files (both bare and with --customize).
        let dry_out = dir.join("dry-out.hier");
        let mut a = base_args(&map_path);
        a.from_hier = Some(bare_hier.clone());
        a.out = Some(dry_out.clone());
        a.dry_run = true;
        let dry_bare = run_junction(a).unwrap();
        assert_eq!(dry_bare["hierarchy"]["has_down"], json!(false));
        assert_eq!(dry_bare["hierarchy"]["bytes"]["down"], json!(0));
        assert_eq!(dry_bare["seconds"]["down"], json!(0.0));
        assert_eq!(dry_bare["hierarchy"]["file_bytes"], json!(null));
        assert!(!dry_out.exists());

        let mut a = base_args(&map_path);
        a.from_hier = Some(bare_hier.clone());
        a.out = Some(dry_out.clone());
        a.dry_run = true;
        a.customize = vec!["safer".into()];
        let dry_cust = run_junction(a).unwrap();
        assert_eq!(dry_cust["hierarchy"]["has_down"], json!(false));
        assert_eq!(dry_cust["hierarchy"]["bytes"]["down"], json!(0));
        assert_eq!(dry_cust["pool"][0]["file"], json!(null));
        assert_eq!(dry_cust["pool"][0]["file_bytes"], json!(null));
        let safer_prof = weights::Profile::of(&g, "safer", &cost::Params::builtin("safer", None).unwrap());
        assert!(!weights::path_for(&dry_out, &safer_prof).exists());

        // 6. --from-hier on stripped .hier with --customize, --prune-dominated, and --distance
        //    succeeds without building `down` (`seconds.down == 0.0`).
        let mut a = base_args(&map_path);
        a.from_hier = Some(bare_hier.clone());
        a.customize = vec!["safer".into()];
        a.prune_dominated = true;
        a.distance = true;
        let from_summary = run_junction(a).unwrap();
        assert_eq!(from_summary["hierarchy"]["has_down"], json!(false));
        assert_eq!(from_summary["hierarchy"]["bytes"]["down"], json!(0));
        assert_eq!(from_summary["seconds"]["down"], json!(0.0));
        assert_eq!(from_summary["distance"]["scope"], json!("rider"));
        let pool_from = hierarchy::Pool::load(&bare_hier, &g).unwrap();
        assert!(!pool_from.has_down());
        assert_eq!(pool_from.profiles.len(), 1);
        assert!(pool_from.distance.is_some());

        // 7. Full build vs --no-down build with --customize and --distance produce identical hierarchy id, weight codes, and distance sidecar.
        let full_dir = dir.join("full");
        let serv_dir = dir.join("serv");
        std::fs::create_dir_all(&full_dir).unwrap();
        std::fs::create_dir_all(&serv_dir).unwrap();
        let full_hier = full_dir.join("map.swmap.hier");
        let serv_hier = serv_dir.join("map.swmap.hier");

        let mut a_full = base_args(&map_path);
        a_full.out = Some(full_hier.clone());
        a_full.customize = vec!["safer".into(), "direct".into()];
        a_full.distance = true;
        let full_summary = run_junction(a_full).unwrap();
        assert_eq!(full_summary["hierarchy"]["has_down"], json!(true));
        assert!(full_summary["hierarchy"]["bytes"]["down"].as_u64().unwrap() > 0);

        let mut a_serv = base_args(&map_path);
        a_serv.no_down = true;
        a_serv.out = Some(serv_hier.clone());
        a_serv.customize = vec!["safer".into(), "direct".into()];
        a_serv.distance = true;
        let serv_summary = run_junction(a_serv).unwrap();
        assert_eq!(serv_summary["hierarchy"]["has_down"], json!(false));
        assert_eq!(serv_summary["hierarchy"]["bytes"]["down"], json!(0));
        assert_eq!(serv_summary["seconds"]["down"], json!(0.0));
        assert_eq!(serv_summary["hierarchy"]["bytes"]["query"], full_summary["hierarchy"]["bytes"]["query"]);
        assert_eq!(serv_summary["distance"]["scope"], json!("rider"));

        assert!(std::fs::metadata(&serv_hier).unwrap().len() < std::fs::metadata(&full_hier).unwrap().len());
        let p_full = hierarchy::Pool::load(&full_hier, &g).unwrap();
        let p_serv = hierarchy::Pool::load(&serv_hier, &g).unwrap();
        assert!(p_full.has_down() && !p_serv.has_down());
        assert_eq!(p_full.id, p_serv.id);
        assert_eq!(p_full.profiles.len(), 2);
        assert_eq!(p_serv.profiles.len(), 2);
        assert!(p_full.distance.is_some() && p_serv.distance.is_some());
        assert_eq!(p_full.distance.as_ref().unwrap().bytes(), p_serv.distance.as_ref().unwrap().bytes());
        for name in ["safer", "direct"] {
            let prof = weights::Profile::of(&g, name, &cost::Params::builtin(name, None).unwrap());
            let w_full = weights::load(&weights::path_for(&full_hier, &prof), &g, &p_full.id, p_full.topology().n_arcs()).unwrap();
            let w_serv = weights::load(&weights::path_for(&serv_hier, &prof), &g, &p_serv.id, p_serv.topology().n_arcs()).unwrap();
            let (weights::ArcWeights::U16(fu), weights::ArcWeights::U16(fd)) = (&w_full.up, &w_full.down) else {
                panic!("expected u16 weights");
            };
            let (weights::ArcWeights::U16(su), weights::ArcWeights::U16(sd)) = (&w_serv.up, &w_serv.down) else {
                panic!("expected u16 weights");
            };
            assert_eq!(fu.as_slice(), su.as_slice());
            assert_eq!(fd.as_slice(), sd.as_slice());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tt_format_2_flags_and_no_down_combinations() {
        let (dir, map_path) = fixture("tt-v2");
        let g = graph::load(&map_path).unwrap();

        // 1. Invalid `--tt-format` and `--tt-hot-min 0` fail fast.
        let mut a = base_args(&map_path);
        a.tt_format = 4;
        assert!(run(a).is_err());

        let mut a = base_args(&map_path);
        a.tt_hot_min = 0;
        assert!(run(a).is_err());

        // 2. `--no-down --turn-tables safer --tt-format 2 --tt-hot-min 4` succeeds and produces
        //    a serving `.hier` (`has_down = false`) + `SWTTCH02` `.tt` loadable without `order`.
        let serv_hier = dir.join("serv-v2.swmap.hier");
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.out = Some(serv_hier.clone());
        a.turn_tables = vec!["safer".into()];
        a.tt_format = 2;
        a.tt_hot_min = 4;
        let summary = run_junction(a).unwrap();
        assert_eq!(summary["hierarchy"]["has_down"], json!(false));
        assert_eq!(summary["hierarchy"]["bytes"]["down"], json!(0));
        assert_eq!(summary["turn_tables"][0]["format"], json!(2));
        assert!(summary["turn_tables"][0]["hot_count"].as_u64().unwrap() > 0);
        assert!(summary["turn_tables"][0]["file_bytes"].as_u64().unwrap() > 0);

        let pool = hierarchy::Pool::load(&serv_hier, &g).unwrap();
        assert!(!pool.has_down());
        assert_eq!(pool.turn_tables.len(), 1);
        assert!(pool.refused.is_empty(), "{:?}", pool.refused);
        assert!(pool.order.get().is_none());
        assert_eq!(pool.order_bytes(), 0);
        let safer = cost::Params::builtin("safer", None).unwrap();
        assert_eq!(pool.turn_table_for(&g, &safer).unwrap().format_version(), 2);

        // 3. `--from-hier <serv.hier> --turn-tables direct --tt-format 2` succeeds.
        let mut a = base_args(&map_path);
        a.from_hier = Some(serv_hier.clone());
        a.turn_tables = vec!["direct".into()];
        a.tt_format = 2;
        a.tt_hot_min = 4;
        let summary2 = run_junction(a).unwrap();
        assert_eq!(summary2["hierarchy"]["has_down"], json!(false));
        assert_eq!(summary2["turn_tables"][0]["format"], json!(2));

        let pool2 = hierarchy::Pool::load(&serv_hier, &g).unwrap();
        assert!(!pool2.has_down());
        assert_eq!(pool2.turn_tables.len(), 2);
        assert!(pool2.refused.is_empty(), "{:?}", pool2.refused);
        assert!(pool2.order.get().is_none());

        // 4. `--from-hier <serv.hier> --turn-tables car --tt-format 2 --dry-run` succeeds without writing.
        let mut a = base_args(&map_path);
        a.from_hier = Some(serv_hier.clone());
        a.turn_tables = vec!["car".into()];
        a.tt_format = 2;
        a.tt_hot_min = 4;
        a.dry_run = true;
        let dry_summary = run_junction(a).unwrap();
        assert_eq!(dry_summary["turn_tables"][0]["format"], json!(2));
        assert_eq!(dry_summary["turn_tables"][0]["file"], json!(null));
        assert_eq!(dry_summary["turn_tables"][0]["file_bytes"], json!(null));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tt_format_3_parametric_cli_and_range_parsing() {
        let (dir, map_path) = fixture("tt-v3");
        let g = graph::load(&map_path).unwrap();

        // 1. `is_parametric_tt_name` identifies `-parametric` and `-range-` names.
        assert!(is_parametric_tt_name("safer-parametric"));
        assert!(is_parametric_tt_name("safer-range-100-1600"));
        assert!(!is_parametric_tt_name("safer"));
        assert!(!is_parametric_tt_name("safer-at-800"));

        // 2. Rejects `--tt-format 1` with a parametric profile and rejects invalid ranges.
        let mut a = base_args(&map_path);
        a.tt_format = 1;
        a.turn_tables = vec!["safer-parametric".into()];
        let err = run(a).unwrap_err().to_string();
        assert!(err.contains("parametric") && err.contains("--tt-format"), "{err}");

        for bad in ["safer-range-800-200", "safer-range-0-800", "safer-range-bad", "car-parametric"] {
            let mut a = base_args(&map_path);
            a.no_down = true;
            a.tt_format = 3;
            a.turn_tables = vec![bad.into()];
            assert!(run(a).is_err(), "expected error for invalid parametric profile '{bad}'");
        }

        // 3. `--no-down --turn-tables safer-parametric,direct --tt-format 2` builds
        //    `safer-parametric` as SWTTCH03 (`format: 3`) and `direct` as SWTTCH02 (`format: 2`).
        let serv_hier = dir.join("serv-v3.swmap.hier");
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.out = Some(serv_hier.clone());
        a.turn_tables = vec!["safer-parametric".into(), "direct".into()];
        a.tt_format = 2;
        a.tt_hot_min = 4;
        let summary = run_junction(a).unwrap();
        assert_eq!(summary["hierarchy"]["has_down"], json!(false));
        assert_eq!(summary["turn_tables"][0]["profile"], json!("safer-parametric"));
        assert_eq!(summary["turn_tables"][0]["format"], json!(3));
        assert!(summary["turn_tables"][0]["parametric"]["pin_rungs"].is_array());
        assert!(summary["turn_tables"][0]["up_segments"].as_u64().unwrap() > 0);
        assert!(summary["turn_tables"][0]["down_segments"].as_u64().unwrap() > 0);
        assert!(summary["turn_tables"][0]["loop_segments"].is_u64());
        assert!(summary["turn_tables"][0]["hot_count"].as_u64().unwrap() > 0);
        assert_eq!(summary["turn_tables"][1]["profile"], json!("direct"));
        assert_eq!(summary["turn_tables"][1]["format"], json!(2));

        let pool = hierarchy::Pool::load(&serv_hier, &g).unwrap();
        assert!(!pool.has_down());
        assert!(pool.refused.is_empty(), "{:?}", pool.refused);
        assert!(pool.order.get().is_none(), "V3+V2 pool must not allocate order");
        assert_eq!(pool.turn_tables.len(), 2);

        let safer = cost::Params::builtin("safer", None).unwrap();
        assert_eq!(pool.turn_table_for(&g, &safer).unwrap().format_version(), 3);
        let mut safer_800 = safer.clone();
        safer_800.distance_influence = 800.0;
        assert_eq!(pool.turn_table_for(&g, &safer_800).unwrap().format_version(), 3);
        assert!(pool.has_static_turn_table(&g, &safer_800));
        let direct = cost::Params::builtin("direct", None).unwrap();
        assert_eq!(pool.turn_table_for(&g, &direct).unwrap().format_version(), 2);

        // 4. `--from-hier <serv.hier> --turn-tables safer-range-100-1600 --tt-format 3`
        //    succeeds on `--no-down` and covers `[100, 1600]`.
        let range_hier = dir.join("range-v3.swmap.hier");
        let mut a = base_args(&map_path);
        a.no_down = true;
        a.out = Some(range_hier.clone());
        a.turn_tables = vec!["safer-range-100-1600".into()];
        a.tt_format = 3;
        a.tt_hot_min = 4;
        let range_summary = run_junction(a).unwrap();
        assert_eq!(range_summary["turn_tables"][0]["format"], json!(3));
        assert_eq!(range_summary["turn_tables"][0]["parametric"]["d_min"], json!(100.0));
        assert_eq!(range_summary["turn_tables"][0]["parametric"]["d_max"], json!(1600.0));

        let rpool = hierarchy::Pool::load(&range_hier, &g).unwrap();
        assert!(rpool.refused.is_empty(), "{:?}", rpool.refused);
        let mut safer_150 = safer.clone();
        safer_150.distance_influence = 150.0;
        assert_eq!(rpool.turn_table_for(&g, &safer_150).unwrap().format_version(), 3);
        let mut safer_3200 = safer.clone();
        safer_3200.distance_influence = 3200.0;
        assert!(rpool.turn_table_for(&g, &safer_3200).is_none());

        // 5. `--dry-run` with `safer-parametric` succeeds without writing files.
        let dry_hier = dir.join("dry-v3.swmap.hier");
        let mut a = base_args(&map_path);
        a.from_hier = Some(serv_hier);
        a.out = Some(dry_hier.clone());
        a.turn_tables = vec!["explore-parametric".into()];
        a.tt_format = 3;
        a.tt_hot_min = 4;
        a.dry_run = true;
        let dry = run_junction(a).unwrap();
        assert_eq!(dry["turn_tables"][0]["format"], json!(3));
        assert_eq!(dry["turn_tables"][0]["file"], json!(null));
        assert_eq!(dry["turn_tables"][0]["file_bytes"], json!(null));
        assert!(!dry_hier.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
