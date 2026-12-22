//! Disk serialization and memory-mapped loading for `SWTTCH01` sidecars.

use super::super::weights::stamp_of;
use super::super::{Down, Hierarchy};
use super::{Customized, FORMAT, LONG_ARC, LoopEntry, MAGIC, Profile, TurnTable, WIDE_PORT};
use crate::graph::{Graph, NONE};
use crate::sections::MappedSections;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// Serializes canonical `SWTTCH01` metadata bytes shared by [`write`] and
/// streaming [`super::customize::customize_to_file_with_prep`].
pub(crate) fn build_meta_bytes(
    meta: &Value,
    g: &Graph,
    hierarchy_id: &str,
    profile: &Profile,
    junctions: usize,
    arcs: usize,
    counts: super::Counts,
) -> Result<Vec<u8>> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["stamp"] = stamp_of(g, hierarchy_id);
    meta["junctions"] = junctions.into();
    meta["arcs"] = arcs.into();
    meta["counts"] = serde_json::to_value(counts)?;
    Ok(serde_json::to_vec(&meta)?)
}

/// Writes a customized turn-table CCH sidecar atomically; returns file bytes.
pub fn write(path: &Path, g: &Graph, hierarchy_id: &str, profile: &Profile, c: &Customized, meta: &Value) -> Result<u64> {
    let meta = build_meta_bytes(
        meta,
        g,
        hierarchy_id,
        profile,
        c.up_node_first.len().saturating_sub(1),
        c.up_arc_len.len(),
        c.counts,
    )?;
    let secs: [(&str, &[u8]); 18] = [
        ("graph_id", &g.graph_id),
        ("up_node_first", bytemuck::cast_slice(&c.up_node_first)),
        ("down_node_first", bytemuck::cast_slice(&c.down_node_first)),
        ("up_arc_len", &c.up_arc_len),
        ("down_arc_len", &c.down_arc_len),
        ("up_ports", &c.up_ports),
        ("up_weights", bytemuck::cast_slice(&c.up_weights)),
        ("down_ports", &c.down_ports),
        ("down_weights", bytemuck::cast_slice(&c.down_weights)),
        ("up_long", bytemuck::cast_slice(&c.up_long)),
        ("down_long", bytemuck::cast_slice(&c.down_long)),
        ("up_wide", bytemuck::cast_slice(&c.up_wide)),
        ("down_wide", bytemuck::cast_slice(&c.down_wide)),
        ("loop_bits", bytemuck::cast_slice(&c.loop_bits)),
        ("loop_nodes", bytemuck::cast_slice(&c.loop_nodes)),
        ("loop_first", bytemuck::cast_slice(&c.loop_first)),
        ("loop_entries", bytemuck::cast_slice(&c.loop_entries)),
        ("meta", &meta),
    ];
    crate::sections::write_atomic(path, MAGIC, &secs)
}

/// A mapped turn-table CCH file with its validated metadata.
pub struct Loaded {
    pub table: Arc<TurnTable>,
    pub meta: Value,
}

/// Maximum junction count for automatic full O(N) entry-by-entry validation
/// during `turn_table::load`. Larger regional/continental sidecars validate
/// magic, graph_id, meta, section lengths, and CSR boundary offsets in O(1) so
/// mmap startup stays lazy; call `load_verified` for full O(N) checks.
const DEEP_VERIFY_NODE_LIMIT: usize = 1_000_000;

/// Maps and validates a `SWTTCH01` sidecar against `g`, `hierarchy_id`, and `topology`.
///
/// Runs full O(N) entry validation automatically for graphs up to `1_000_000`
/// junctions; larger graphs run O(1) structural checks so mmap startup stays lazy.
pub fn load(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>, down: Arc<Down>, order: Arc<OnceLock<Vec<u32>>>) -> Result<Loaded> {
    let ctx = LoadContext {
        g,
        hierarchy_id,
        topology,
        down,
        order,
    };
    load_inner(path, ctx, DEEP_VERIFY_NODE_LIMIT, false)
}

/// Like `load`, but always runs full O(N) arc, port, weight, escape-table, and
/// lower-loop verification regardless of graph size (faulting cold pages).
pub fn load_verified(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>, down: Arc<Down>, order: Arc<OnceLock<Vec<u32>>>) -> Result<Loaded> {
    let ctx = LoadContext {
        g,
        hierarchy_id,
        topology,
        down,
        order,
    };
    load_inner(path, ctx, DEEP_VERIFY_NODE_LIMIT, true)
}

struct LoadContext<'a> {
    g: &'a Graph,
    hierarchy_id: &'a str,
    topology: Arc<Hierarchy>,
    down: Arc<Down>,
    order: Arc<OnceLock<Vec<u32>>>,
}

fn load_inner(path: &Path, ctx: LoadContext<'_>, deep_limit: usize, force_deep: bool) -> Result<Loaded> {
    let LoadContext {
        g,
        hierarchy_id,
        topology,
        down,
        order,
    } = ctx;
    let secs = MappedSections::open(path, MAGIC)?;
    let graph_id = secs.get("graph_id").context("no graph_id")?;
    ensure!(
        graph_id == g.graph_id,
        "{} was customized for another map or hierarchy (graph_id mismatch); rebuild turn tables",
        path.display()
    );
    let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?)?;
    if meta["format"] != FORMAT {
        bail!("{} is turn-table format {}, not {FORMAT}", path.display(), meta["format"]);
    }
    if meta["stamp"] != stamp_of(g, hierarchy_id) {
        bail!(
            "{} was customized for another map, weights version, areas, or hierarchy; rebuild turn tables",
            path.display()
        );
    }
    let n = topology.n_states();
    let m = topology.n_arcs();
    ensure!(n == g.n_nodes(), "{}: topology node count {n} != graph nodes {}", path.display(), g.n_nodes());
    ensure!(meta["junctions"] == n && meta["arcs"] == m, "{}: hierarchy dimensions mismatch", path.display());

    let up_node_first = secs.slice::<u32>("up_node_first")?;
    let down_node_first = secs.slice::<u32>("down_node_first")?;
    let up_arc_len = secs.slice::<u8>("up_arc_len")?;
    let down_arc_len = secs.slice::<u8>("down_arc_len")?;
    let up_ports = secs.slice::<u8>("up_ports")?;
    let up_weights = secs.slice::<f32>("up_weights")?;
    let down_ports = secs.slice::<u8>("down_ports")?;
    let down_weights = secs.slice::<f32>("down_weights")?;
    let up_long = secs.slice::<[u32; 2]>("up_long")?;
    let down_long = secs.slice::<[u32; 2]>("down_long")?;
    let up_wide = secs.slice::<[u32; 2]>("up_wide")?;
    let down_wide = secs.slice::<[u32; 2]>("down_wide")?;
    let loop_bits = secs.slice::<u32>("loop_bits")?;
    let loop_nodes = secs.slice::<u32>("loop_nodes")?;
    let loop_first = secs.slice::<u32>("loop_first")?;
    let loop_entries = secs.slice::<LoopEntry>("loop_entries")?;

    ensure!(
        up_node_first.len() == n + 1 && down_node_first.len() == n + 1,
        "{}: node_first length mismatch",
        path.display()
    );
    ensure!(up_arc_len.len() == m && down_arc_len.len() == m, "{}: arc_len length mismatch", path.display());
    ensure!(
        up_ports.len() == up_weights.len() && down_ports.len() == down_weights.len(),
        "{}: ports/weights length mismatch",
        path.display()
    );
    ensure!(
        up_node_first[0] == 0 && up_node_first[n] as usize == up_weights.len() && down_node_first[0] == 0 && down_node_first[n] as usize == down_weights.len(),
        "{}: invalid node_first boundary offsets",
        path.display()
    );
    ensure!(
        loop_bits.len() == n.div_ceil(32)
            && loop_nodes.len() <= n
            && loop_first.len() == loop_nodes.len() + 1
            && loop_first[0] == 0
            && loop_first[loop_nodes.len()] as usize == loop_entries.len(),
        "{}: invalid loop section sizes",
        path.display()
    );

    if force_deep || n <= deep_limit {
        validate_long(&up_long, m, "up_long", path)?;
        validate_long(&down_long, m, "down_long", path)?;
        validate_wide(&up_wide, up_ports.len(), "up_wide", path)?;
        validate_wide(&down_wide, down_ports.len(), "down_wide", path)?;

        // Build/reuse validated inverse rank table `order[rank] -> junction`.
        let ord = ensure_order(&topology, &order).with_context(|| format!("{}: invalid hierarchy rank permutation", path.display()))?;

        // Single linear pass verifying monotonic CSR offsets, exact escape-table
        // coverage (rejecting LONG_ARC / WIDE_PORT even when the escape table is
        // empty), port bounds against junction degrees, and finite non-negative weights.
        let mut up_off = 0usize;
        let mut dn_off = 0usize;
        let mut up_long_i = 0usize;
        let mut dn_long_i = 0usize;
        let mut up_wide_i = 0usize;
        let mut dn_wide_i = 0usize;
        let mut prev_arc_hi = 0usize;

        for x in 0..n {
            let arc_lo = topology.up_first[x] as usize;
            let arc_hi = topology.up_first[x + 1] as usize;
            ensure!(
                arc_lo == prev_arc_hi && arc_lo <= arc_hi && arc_hi <= m,
                "{}: invalid topology up_first range [{arc_lo}..{arc_hi}] at rank {x}",
                path.display()
            );
            prev_arc_hi = arc_hi;

            ensure!(
                up_node_first[x] as usize == up_off && down_node_first[x] as usize == dn_off,
                "{}: node_first offset mismatch at rank {x}",
                path.display()
            );
            let deg_x = g.out_arcs(ord[x]).len();

            for arc_idx in arc_lo..arc_hi {
                let y = topology.up_head[arc_idx] as usize;
                ensure!(
                    y > x && y < n,
                    "{}: topology up_head {y} out of range for rank {x} at arc {arc_idx}",
                    path.display()
                );
                let deg_y = g.out_arcs(ord[y]).len();

                // Upward arc x -> y: (out_port_x < deg_x, in_port_y < deg_y).
                let u_cnt = decode_arc_len(up_arc_len[arc_idx], arc_idx, &up_long, &mut up_long_i, "up_long", path)?;
                let u_end = up_off
                    .checked_add(u_cnt)
                    .filter(|&end| end <= up_ports.len())
                    .with_context(|| format!("{}: up entry count overflow at arc {arc_idx}", path.display()))?;
                for e in up_off..u_end {
                    let (a, b) = decode_port_pair(up_ports[e], e, &up_wide, &mut up_wide_i, "up_wide", path)?;
                    ensure!(
                        a < deg_x && b < deg_y,
                        "{}: up port ({a}, {b}) out of bounds ({deg_x}, {deg_y}) at entry {e}",
                        path.display()
                    );
                    let w = up_weights[e];
                    ensure!(w.is_finite() && w >= 0.0, "{}: invalid up weight {w} at entry {e}", path.display());
                }
                up_off = u_end;

                // Downward arc y -> x: (out_port_y < deg_y, in_port_x < deg_x).
                let d_cnt = decode_arc_len(down_arc_len[arc_idx], arc_idx, &down_long, &mut dn_long_i, "down_long", path)?;
                let d_end = dn_off
                    .checked_add(d_cnt)
                    .filter(|&end| end <= down_ports.len())
                    .with_context(|| format!("{}: down entry count overflow at arc {arc_idx}", path.display()))?;
                for e in dn_off..d_end {
                    let (a, b) = decode_port_pair(down_ports[e], e, &down_wide, &mut dn_wide_i, "down_wide", path)?;
                    ensure!(
                        a < deg_y && b < deg_x,
                        "{}: down port ({a}, {b}) out of bounds ({deg_y}, {deg_x}) at entry {e}",
                        path.display()
                    );
                    let w = down_weights[e];
                    ensure!(w.is_finite() && w >= 0.0, "{}: invalid down weight {w} at entry {e}", path.display());
                }
                dn_off = d_end;
            }
        }
        ensure!(
            prev_arc_hi == m && up_off == up_ports.len() && dn_off == down_ports.len(),
            "{}: trailing entries after final rank",
            path.display()
        );
        ensure!(
            up_long_i == up_long.len() && dn_long_i == down_long.len(),
            "{}: unused long arc escape entry",
            path.display()
        );
        ensure!(
            up_wide_i == up_wide.len() && dn_wide_i == down_wide.len(),
            "{}: unused wide port escape entry",
            path.display()
        );

        // Validate loop_nodes (strictly sorted & < n), loop_first (monotonic),
        // loop_entries (ports < deg_x, finite non-negative weights), and loop_bits exact match.
        let mut prev_loop_node: Option<u32> = None;
        for (i, &x) in loop_nodes.iter().enumerate() {
            ensure!((x as usize) < n, "{}: loop_nodes[{i}] = {x} out of range", path.display());
            if let Some(prev) = prev_loop_node {
                ensure!(prev < x, "{}: loop_nodes is not strictly sorted", path.display());
            }
            prev_loop_node = Some(x);
            let lo = loop_first[i] as usize;
            let hi = loop_first[i + 1] as usize;
            ensure!(
                lo <= hi && hi <= loop_entries.len(),
                "{}: invalid loop_first range [{lo}..{hi}] at index {i}",
                path.display()
            );
            let deg_x = g.out_arcs(ord[x as usize]).len();
            for (j, &le) in loop_entries[lo..hi].iter().enumerate() {
                ensure!(
                    (le.p as usize) < deg_x && (le.q as usize) < deg_x,
                    "{}: loop entry ports ({}, {}) out of bounds ({deg_x}) at rank {x} entry {j}",
                    path.display(),
                    le.p,
                    le.q
                );
                ensure!(
                    le.w.is_finite() && le.w >= 0.0,
                    "{}: invalid loop entry weight {} at rank {x} entry {j}",
                    path.display(),
                    le.w
                );
            }
        }
        let mut li = 0usize;
        for (w_idx, &bits) in loop_bits.iter().enumerate() {
            let mut expected = 0u32;
            while li < loop_nodes.len() && (loop_nodes[li] as usize >> 5) == w_idx {
                expected |= 1u32 << (loop_nodes[li] & 31);
                li += 1;
            }
            ensure!(
                bits == expected,
                "{}: loop_bits mismatch at word {w_idx} (got {bits:#010x}, expected {expected:#010x})",
                path.display()
            );
        }
        ensure!(li == loop_nodes.len(), "{}: loop_nodes exceed loop_bits length", path.display());
    }

    let table = Arc::new(TurnTable {
        topology,
        down,
        order,
        up_node_first,
        down_node_first,
        up_arc_len,
        down_arc_len,
        up_ports,
        up_weights,
        down_ports,
        down_weights,
        up_long,
        down_long,
        up_wide,
        down_wide,
        loop_bits,
        loop_nodes,
        loop_first,
        loop_entries,
    });
    Ok(Loaded { table, meta })
}

pub(crate) fn ensure_order<'a>(topology: &Hierarchy, order: &'a OnceLock<Vec<u32>>) -> Result<&'a [u32]> {
    if let Some(existing) = order.get() {
        ensure!(existing.len() == topology.n_states(), "cached order length mismatch");
        return Ok(existing.as_slice());
    }
    let n = topology.n_states();
    ensure!(topology.rank.len() == n, "rank length mismatch");
    let mut ord = vec![NONE; n];
    for (v, &r) in topology.rank.iter().enumerate() {
        ensure!((r as usize) < n, "rank {r} out of range (n={n})");
        ensure!(ord[r as usize] == NONE, "duplicate rank {r}");
        ord[r as usize] = v as u32;
    }
    let _ = order.set(ord);
    Ok(order.get().expect("just initialized").as_slice())
}

fn validate_long(long: &[[u32; 2]], m: usize, label: &str, path: &Path) -> Result<()> {
    let mut prev: Option<u32> = None;
    for &[arc_idx, len] in long {
        ensure!((arc_idx as usize) < m, "{}: {label} arc index {arc_idx} out of range", path.display());
        ensure!(len >= u32::from(LONG_ARC), "{}: {label} length {len} < {LONG_ARC}", path.display());
        if let Some(p) = prev {
            ensure!(p < arc_idx, "{}: {label} is not strictly sorted", path.display());
        }
        prev = Some(arc_idx);
    }
    Ok(())
}

fn validate_wide(wide: &[[u32; 2]], n_entries: usize, label: &str, path: &Path) -> Result<()> {
    let mut prev: Option<u32> = None;
    for &[entry_idx, _] in wide {
        ensure!(
            (entry_idx as usize) < n_entries,
            "{}: {label} entry index {entry_idx} out of range",
            path.display()
        );
        if let Some(p) = prev {
            ensure!(p < entry_idx, "{}: {label} is not strictly sorted", path.display());
        }
        prev = Some(entry_idx);
    }
    Ok(())
}

#[inline]
fn decode_arc_len(len_byte: u8, arc_idx: usize, long: &[[u32; 2]], cursor: &mut usize, label: &str, path: &Path) -> Result<usize> {
    if len_byte != LONG_ARC {
        Ok(usize::from(len_byte))
    } else {
        ensure!(
            *cursor < long.len() && long[*cursor][0] as usize == arc_idx,
            "{}: missing {label} entry for arc {arc_idx}",
            path.display()
        );
        let cnt = long[*cursor][1] as usize;
        *cursor += 1;
        Ok(cnt)
    }
}

#[inline]
fn decode_port_pair(code: u8, entry_idx: usize, wide: &[[u32; 2]], cursor: &mut usize, label: &str, path: &Path) -> Result<(usize, usize)> {
    if code != WIDE_PORT {
        Ok((usize::from(code >> 4), usize::from(code & 0x0F)))
    } else {
        ensure!(
            *cursor < wide.len() && wide[*cursor][0] as usize == entry_idx,
            "{}: missing {label} entry for entry {entry_idx}",
            path.display()
        );
        let packed = wide[*cursor][1];
        *cursor += 1;
        Ok(((packed >> 16) as usize, (packed & 0xFFFF) as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, turn_table};
    use crate::test_support::Network;
    use serde_json::json;

    #[test]
    fn lazy_load_above_limit_skips_deep_scan_while_load_verified_catches_corruption() {
        let nodes: Vec<[i32; 2]> = (0..5).map(|i| [i * 10_000, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..4u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 2,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let down = Arc::new(h.down());
        let id = h.id();
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let mut c = turn_table::customize(&g, &h, &down, &prof);

        let dir = std::env::temp_dir().join(format!("sw-tt-lazy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Valid file: lazy path (deep_limit = 0) succeeds without populating `order`.
        let valid_path = dir.join("valid.tt");
        write(&valid_path, &g, &id, &prof, &c, &json!({})).unwrap();
        let order_lazy = Arc::new(OnceLock::new());
        let ctx = |ord| LoadContext {
            g: &g,
            hierarchy_id: &id,
            topology: h.clone(),
            down: down.clone(),
            order: ord,
        };
        load_inner(&valid_path, ctx(order_lazy.clone()), 0, false).unwrap();
        assert!(order_lazy.get().is_none(), "lazy load > deep_limit must not scan topology.rank");
        load_verified(&valid_path, &g, &id, h.clone(), down.clone(), Arc::new(OnceLock::new())).unwrap();

        // 2. Corrupt weight (NaN): lazy path skips O(N) weight loop, while load_verified rejects it.
        assert!(!c.up_weights.is_empty(), "test graph must have upward entries");
        c.up_weights[0] = f32::NAN;
        let bad_w_path = dir.join("bad-weight.tt");
        write(&bad_w_path, &g, &id, &prof, &c, &json!({})).unwrap();
        load_inner(&bad_w_path, ctx(Arc::new(OnceLock::new())), 0, false).unwrap();
        assert!(load_inner(&bad_w_path, ctx(Arc::new(OnceLock::new())), 0, true).is_err());
        assert!(load_verified(&bad_w_path, &g, &id, h.clone(), down.clone(), Arc::new(OnceLock::new())).is_err());

        // 3. Structural O(1) corruption (bad boundary offset) is ALWAYS caught even on lazy path.
        c.up_weights[0] = 1.0;
        let n = h.n_states();
        c.up_node_first[n] = c.up_node_first[n].wrapping_add(1);
        let bad_hdr_path = dir.join("bad-boundary.tt");
        write(&bad_hdr_path, &g, &id, &prof, &c, &json!({})).unwrap();
        assert!(load_inner(&bad_hdr_path, ctx(Arc::new(OnceLock::new())), 0, false).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
