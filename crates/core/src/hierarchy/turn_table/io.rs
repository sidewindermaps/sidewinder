//! Disk serialization and auto-detecting memory-mapped loading for `SWTTCH01`,
//! `SWTTCH02`, and `SWTTCH03` turn-table CCH sidecars.

use super::super::weights::stamp_for_profile;
use super::super::{Down, Hierarchy};
use super::v2::{self, V2_BLOCK_SHIFT, V2_BLOCK_SIZE, V2_PAGE_ALIGN, V2Data};
use super::v3::{self, FORMAT_V3, MAGIC_V3, ParametricSpec, V3Data};
use super::{Counts, Customized, FORMAT, FORMAT_V2, LONG_ARC, LoopEntry, MAGIC, MAGIC_V2, Profile, TurnTable, TurnTableRepr, V1Data, WIDE_PORT};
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
    counts: Counts,
) -> Result<Vec<u8>> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["stamp"] = stamp_for_profile(g, hierarchy_id, profile.params.depends_on_character());
    meta["junctions"] = junctions.into();
    meta["arcs"] = arcs.into();
    meta["counts"] = serde_json::to_value(counts)?;
    Ok(serde_json::to_vec(&meta)?)
}

/// Serializes canonical `SWTTCH02` metadata bytes for streaming V2 assembly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_meta_bytes_v2(
    meta: &Value,
    g: &Graph,
    hierarchy_id: &str,
    profile: &Profile,
    junctions: usize,
    arcs: usize,
    counts: Counts,
    hot_min: u32,
    hot_count: usize,
    hot_raw_bytes: u64,
    hot_bytes: u64,
) -> Result<Vec<u8>> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT_V2.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["stamp"] = stamp_for_profile(g, hierarchy_id, profile.params.depends_on_character());
    meta["junctions"] = junctions.into();
    meta["arcs"] = arcs.into();
    meta["counts"] = serde_json::to_value(counts)?;
    meta["hot_min"] = hot_min.into();
    meta["hot_count"] = hot_count.into();
    meta["hot_raw_bytes"] = hot_raw_bytes.into();
    meta["hot_bytes"] = hot_bytes.into();
    meta["block_size"] = V2_BLOCK_SIZE.into();
    Ok(serde_json::to_vec(&meta)?)
}

/// Serializes canonical `SWTTCH03` metadata bytes for streaming parametric V3 assembly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_meta_bytes_v3(
    meta: &Value,
    g: &Graph,
    hierarchy_id: &str,
    profile: &Profile,
    spec: &ParametricSpec,
    junctions: usize,
    arcs: usize,
    counts: Counts,
    hot_min: u32,
    hot_count: usize,
    hot_raw_bytes: u64,
    hot_bytes: u64,
) -> Result<Vec<u8>> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT_V3.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["parametric"] = serde_json::to_value(spec)?;
    meta["stamp"] = stamp_for_profile(g, hierarchy_id, profile.params.depends_on_character());
    meta["junctions"] = junctions.into();
    meta["arcs"] = arcs.into();
    meta["counts"] = serde_json::to_value(counts)?;
    meta["hot_min"] = hot_min.into();
    meta["hot_count"] = hot_count.into();
    meta["hot_raw_bytes"] = hot_raw_bytes.into();
    meta["hot_bytes"] = hot_bytes.into();
    meta["block_size"] = V2_BLOCK_SIZE.into();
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

/// Maps and validates a `SWTTCH01`, `SWTTCH02`, or `SWTTCH03` sidecar against `g`,
/// `hierarchy_id`, and `topology` (auto-detecting format by 8-byte magic).
///
/// `down` is required for `SWTTCH01` and optional (`None` allowed) for `SWTTCH02`/`SWTTCH03`.
/// Runs full O(N) validation automatically for graphs up to `1_000_000`
/// junctions; larger graphs run O(1) structural checks so mmap startup stays lazy.
pub fn load(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>, down: Option<Arc<Down>>, order: Arc<OnceLock<Vec<u32>>>) -> Result<Loaded> {
    let ctx = LoadContext {
        g,
        hierarchy_id,
        topology,
        down,
        order,
    };
    load_inner(path, ctx, DEEP_VERIFY_NODE_LIMIT, false)
}

/// Like `load`, but always runs full O(N) record/entry verification regardless
/// of graph size (faulting cold pages).
pub fn load_verified(
    path: &Path,
    g: &Graph,
    hierarchy_id: &str,
    topology: Arc<Hierarchy>,
    down: Option<Arc<Down>>,
    order: Arc<OnceLock<Vec<u32>>>,
) -> Result<Loaded> {
    let ctx = LoadContext {
        g,
        hierarchy_id,
        topology,
        down,
        order,
    };
    load_inner(path, ctx, DEEP_VERIFY_NODE_LIMIT, true)
}

pub(super) struct LoadContext<'a> {
    pub(super) g: &'a Graph,
    pub(super) hierarchy_id: &'a str,
    pub(super) topology: Arc<Hierarchy>,
    pub(super) down: Option<Arc<Down>>,
    pub(super) order: Arc<OnceLock<Vec<u32>>>,
}

pub(super) fn load_inner(path: &Path, ctx: LoadContext<'_>, deep_limit: usize, force_deep: bool) -> Result<Loaded> {
    let (secs, magic) = MappedSections::open_any(path, &[MAGIC, MAGIC_V2, MAGIC_V3])?;
    let graph_id = secs.get("graph_id").context("no graph_id")?;
    ensure!(
        graph_id == ctx.g.graph_id,
        "{} was customized for another map or hierarchy (graph_id mismatch); rebuild turn tables",
        path.display()
    );
    let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta")?)?;
    let params: crate::cost::Params = serde_json::from_value(meta["key"]["params"].clone()).context("turn-table meta key has no parameters")?;
    if meta["stamp"] != stamp_for_profile(ctx.g, ctx.hierarchy_id, params.depends_on_character()) {
        bail!(
            "{} was customized for another map, weights version, areas, character sidecar, or hierarchy; rebuild turn tables",
            path.display()
        );
    }
    let n = ctx.topology.n_states();
    let m = ctx.topology.n_arcs();
    ensure!(
        n == ctx.g.n_nodes(),
        "{}: topology node count {n} != graph nodes {}",
        path.display(),
        ctx.g.n_nodes()
    );
    ensure!(meta["junctions"] == n && meta["arcs"] == m, "{}: hierarchy dimensions mismatch", path.display());

    match &magic {
        m_v1 if m_v1 == MAGIC => load_v1(path, secs, meta, ctx, deep_limit, force_deep),
        m_v2 if m_v2 == MAGIC_V2 => load_v2(path, secs, meta, ctx, deep_limit, force_deep),
        m_v3 if m_v3 == MAGIC_V3 => load_v3(path, secs, meta, &params, ctx, deep_limit, force_deep),
        _ => unreachable!("open_any validated magic"),
    }
}

fn load_v1(path: &Path, secs: MappedSections, meta: Value, ctx: LoadContext<'_>, deep_limit: usize, force_deep: bool) -> Result<Loaded> {
    let LoadContext { g, topology, down, order, .. } = ctx;
    if meta["format"] != FORMAT {
        bail!("{} is turn-table format {}, not {FORMAT}", path.display(), meta["format"]);
    }
    let Some(down) = down else {
        bail!(
            "{}: hierarchy has no downward topology; rebuild without --no-down for SWTTCH01 turn-table sidecars (or use SWTTCH02/SWTTCH03)",
            path.display()
        );
    };
    let n = topology.n_states();
    let m = topology.n_arcs();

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

    let counts: Counts = serde_json::from_value(meta["counts"].clone()).unwrap_or_default();
    let table = Arc::new(TurnTable {
        topology,
        down: Some(down),
        order,
        counts,
        repr: TurnTableRepr::V1(Box::new(V1Data {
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
        })),
    });
    Ok(Loaded { table, meta })
}

fn load_v2(path: &Path, secs: MappedSections, meta: Value, ctx: LoadContext<'_>, deep_limit: usize, force_deep: bool) -> Result<Loaded> {
    let LoadContext { g, topology, down, .. } = ctx;
    if meta["format"] != FORMAT_V2 {
        bail!("{} is turn-table format {}, not {FORMAT_V2}", path.display(), meta["format"]);
    }
    let n = topology.n_states();

    let hot_min_u64 = meta["hot_min"]
        .as_u64()
        .with_context(|| format!("{}: missing or invalid SWTTCH02 meta.hot_min", path.display()))?;
    let hot_min = u32::try_from(hot_min_u64).with_context(|| format!("{}: meta.hot_min overflow", path.display()))?;
    ensure!(hot_min >= 1, "{}: meta.hot_min must be >= 1", path.display());

    let hot_count = usize::try_from(
        meta["hot_count"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH02 meta.hot_count", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_count overflow", path.display()))?;
    let hot_raw_bytes = usize::try_from(
        meta["hot_raw_bytes"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH02 meta.hot_raw_bytes", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_raw_bytes overflow", path.display()))?;
    let hot_bytes = usize::try_from(
        meta["hot_bytes"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH02 meta.hot_bytes", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_bytes overflow", path.display()))?;
    let block_size = meta["block_size"]
        .as_u64()
        .with_context(|| format!("{}: missing or invalid SWTTCH02 meta.block_size", path.display()))?;
    ensure!(
        block_size == V2_BLOCK_SIZE as u64,
        "{}: unsupported SWTTCH02 block_size {block_size} (expected {V2_BLOCK_SIZE})",
        path.display()
    );

    let hot_ranks = secs.slice::<u32>("hot_ranks")?;
    let hot_rank_pos = secs.slice::<u32>("hot_rank_pos")?;
    let block_off = secs.slice::<u64>("block_off")?;
    let rec_rel = secs.slice::<u32>("rec_rel")?;
    let records = secs.slice::<u8>("records")?;

    ensure!(hot_count <= n, "{}: hot_count {hot_count} > n {n}", path.display());
    ensure!(
        hot_ranks.len() == hot_count && hot_rank_pos.len() == hot_count,
        "{}: hot_ranks/hot_rank_pos length mismatch",
        path.display()
    );
    ensure!(
        block_off.len() == n.div_ceil(V2_BLOCK_SIZE) + 1,
        "{}: block_off length mismatch (got {}, expected {})",
        path.display(),
        block_off.len(),
        n.div_ceil(V2_BLOCK_SIZE) + 1
    );
    ensure!(rec_rel.len() == n, "{}: rec_rel length mismatch", path.display());
    ensure!(
        (hot_bytes & (V2_PAGE_ALIGN - 1)) == 0,
        "{}: hot_bytes {hot_bytes} is not {V2_PAGE_ALIGN}-byte aligned",
        path.display()
    );
    ensure!(
        hot_raw_bytes <= hot_bytes && hot_bytes <= records.len(),
        "{}: invalid hot byte bounds (raw={hot_raw_bytes}, aligned={hot_bytes}, records={})",
        path.display(),
        records.len()
    );
    if hot_count == 0 {
        ensure!(
            hot_raw_bytes == 0 && hot_bytes == 0,
            "{}: hot_count == 0 requires hot_raw_bytes == 0 && hot_bytes == 0",
            path.display()
        );
    } else {
        ensure!(
            hot_raw_bytes > 0 && (hot_raw_bytes & 3) == 0 && hot_bytes == hot_raw_bytes.next_multiple_of(V2_PAGE_ALIGN),
            "{}: invalid hot_raw_bytes={hot_raw_bytes} / hot_bytes={hot_bytes} for hot_count={hot_count}",
            path.display()
        );
    }
    ensure!(
        block_off[0] == 0 && *block_off.last().unwrap() == records.len() as u64,
        "{}: invalid block_off boundary offsets",
        path.display()
    );
    if !records.is_empty() {
        ensure!(
            (records.as_ptr() as usize & 3) == 0,
            "{}: SWTTCH02 records section is not 4-byte aligned",
            path.display()
        );
    }
    if n > 0 {
        ensure!(rec_rel[0] == 0, "{}: rec_rel[0] must be 0", path.display());
    }
    if hot_count > 0 && hot_count < n {
        let first_cold = block_off[hot_count >> V2_BLOCK_SHIFT].checked_add(u64::from(rec_rel[hot_count]));
        ensure!(
            first_cold == Some(hot_bytes as u64),
            "{}: first cold record offset {first_cold:?} != hot_bytes {hot_bytes}",
            path.display()
        );
    } else if hot_count == n {
        ensure!(
            records.len() == hot_bytes,
            "{}: hot_count == n requires records.len() ({}) == hot_bytes ({hot_bytes})",
            path.display(),
            records.len()
        );
    }

    let v2 = V2Data {
        n,
        hot_min,
        hot_count,
        hot_raw_bytes,
        hot_bytes,
        hot_ranks,
        hot_rank_pos,
        block_off,
        rec_rel,
        records,
    };

    if force_deep || n <= deep_limit {
        v2::validate_v2_deep(&v2, g, &topology, path)?;
    }

    let counts: Counts = serde_json::from_value(meta["counts"].clone()).unwrap_or_default();
    let table = Arc::new(TurnTable {
        topology,
        down,
        order: Arc::new(OnceLock::new()),
        counts,
        repr: TurnTableRepr::V2(Box::new(v2)),
    });
    Ok(Loaded { table, meta })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyParametricSpec {
    d_min: f32,
    d_max: f32,
    pin_rungs: Vec<f32>,
    td_eps: f32,
    online_eps: f32,
    online_min_sub: u32,
    online_min_segs: u32,
}

impl From<KeyParametricSpec> for ParametricSpec {
    fn from(k: KeyParametricSpec) -> Self {
        Self {
            d_min: k.d_min,
            d_max: k.d_max,
            td_eps: k.td_eps,
            online_eps: k.online_eps,
            online_min_sub: k.online_min_sub,
            online_min_segs: k.online_min_segs,
            pin_rungs: k.pin_rungs,
        }
    }
}

fn load_v3(
    path: &Path,
    secs: MappedSections,
    meta: Value,
    params: &crate::cost::Params,
    ctx: LoadContext<'_>,
    deep_limit: usize,
    force_deep: bool,
) -> Result<Loaded> {
    let LoadContext { g, topology, down, .. } = ctx;
    if meta["format"] != FORMAT_V3 {
        bail!("{} is turn-table format {}, not {FORMAT_V3}", path.display(), meta["format"]);
    }
    ensure!(
        !params.is_car() && !params.alleycat && params.nonnegative_turns() && params.distance_influence == 0.0,
        "{}: invalid base params for SWTTCH03 sidecar",
        path.display()
    );
    let spec: ParametricSpec =
        serde_json::from_value(meta["parametric"].clone()).with_context(|| format!("{}: missing or invalid SWTTCH03 meta.parametric", path.display()))?;
    spec.validate()
        .with_context(|| format!("{}: invalid SWTTCH03 meta.parametric", path.display()))?;
    let key_param: KeyParametricSpec = serde_json::from_value(meta["key"]["parametric_distance_influence"].clone())
        .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.key.parametric_distance_influence", path.display()))?;
    let key_spec = ParametricSpec::from(key_param);
    ensure!(
        key_spec == spec,
        "{}: SWTTCH03 meta.key.parametric_distance_influence disagrees with meta.parametric",
        path.display()
    );

    let n = topology.n_states();

    let hot_min_u64 = meta["hot_min"]
        .as_u64()
        .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.hot_min", path.display()))?;
    let hot_min = u32::try_from(hot_min_u64).with_context(|| format!("{}: meta.hot_min overflow", path.display()))?;
    ensure!(hot_min >= 1, "{}: meta.hot_min must be >= 1", path.display());

    let hot_count = usize::try_from(
        meta["hot_count"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.hot_count", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_count overflow", path.display()))?;
    let hot_raw_bytes = usize::try_from(
        meta["hot_raw_bytes"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.hot_raw_bytes", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_raw_bytes overflow", path.display()))?;
    let hot_bytes = usize::try_from(
        meta["hot_bytes"]
            .as_u64()
            .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.hot_bytes", path.display()))?,
    )
    .with_context(|| format!("{}: meta.hot_bytes overflow", path.display()))?;
    let block_size = meta["block_size"]
        .as_u64()
        .with_context(|| format!("{}: missing or invalid SWTTCH03 meta.block_size", path.display()))?;
    ensure!(
        block_size == V2_BLOCK_SIZE as u64,
        "{}: unsupported SWTTCH03 block_size {block_size} (expected {V2_BLOCK_SIZE})",
        path.display()
    );

    let hot_ranks = secs.slice::<u32>("hot_ranks")?;
    let hot_rank_pos = secs.slice::<u32>("hot_rank_pos")?;
    let block_off = secs.slice::<u64>("block_off")?;
    let rec_rel = secs.slice::<u32>("rec_rel")?;
    let records = secs.slice::<u8>("records")?;

    ensure!(hot_count <= n, "{}: hot_count {hot_count} > n {n}", path.display());
    ensure!(
        hot_ranks.len() == hot_count && hot_rank_pos.len() == hot_count,
        "{}: hot_ranks/hot_rank_pos length mismatch",
        path.display()
    );
    ensure!(
        block_off.len() == n.div_ceil(V2_BLOCK_SIZE) + 1,
        "{}: block_off length mismatch (got {}, expected {})",
        path.display(),
        block_off.len(),
        n.div_ceil(V2_BLOCK_SIZE) + 1
    );
    ensure!(rec_rel.len() == n, "{}: rec_rel length mismatch", path.display());
    ensure!(
        (hot_bytes & (V2_PAGE_ALIGN - 1)) == 0,
        "{}: hot_bytes {hot_bytes} is not {V2_PAGE_ALIGN}-byte aligned",
        path.display()
    );
    ensure!(
        hot_raw_bytes <= hot_bytes && hot_bytes <= records.len(),
        "{}: invalid hot byte bounds (raw={hot_raw_bytes}, aligned={hot_bytes}, records={})",
        path.display(),
        records.len()
    );
    if hot_count == 0 {
        ensure!(
            hot_raw_bytes == 0 && hot_bytes == 0,
            "{}: hot_count == 0 requires hot_raw_bytes == 0 && hot_bytes == 0",
            path.display()
        );
    } else {
        ensure!(
            hot_raw_bytes > 0 && (hot_raw_bytes & 3) == 0 && hot_bytes == hot_raw_bytes.next_multiple_of(V2_PAGE_ALIGN),
            "{}: invalid hot_raw_bytes={hot_raw_bytes} / hot_bytes={hot_bytes} for hot_count={hot_count}",
            path.display()
        );
    }
    ensure!(
        block_off[0] == 0 && *block_off.last().unwrap() == records.len() as u64,
        "{}: invalid block_off boundary offsets",
        path.display()
    );
    if !records.is_empty() {
        ensure!(
            (records.as_ptr() as usize & 3) == 0,
            "{}: SWTTCH03 records section is not 4-byte aligned",
            path.display()
        );
    }
    if n > 0 {
        ensure!(rec_rel[0] == 0, "{}: rec_rel[0] must be 0", path.display());
    }
    if hot_count > 0 && hot_count < n {
        let first_cold = block_off[hot_count >> V2_BLOCK_SHIFT].checked_add(u64::from(rec_rel[hot_count]));
        ensure!(
            first_cold == Some(hot_bytes as u64),
            "{}: first cold record offset {first_cold:?} != hot_bytes {hot_bytes}",
            path.display()
        );
    } else if hot_count == n {
        ensure!(
            records.len() == hot_bytes,
            "{}: hot_count == n requires records.len() ({}) == hot_bytes ({hot_bytes})",
            path.display(),
            records.len()
        );
    }

    let v3 = V3Data {
        instance_id: V3Data::next_instance_id(),
        n,
        spec,
        hot_min,
        hot_count,
        hot_raw_bytes,
        hot_bytes,
        hot_ranks,
        hot_rank_pos,
        block_off,
        rec_rel,
        records,
    };

    if force_deep || n <= deep_limit {
        v3::format::validate_v3_deep(&v3, g, &topology, path)?;
    }

    let counts: Counts = serde_json::from_value(meta["counts"].clone()).unwrap_or_default();
    let table = Arc::new(TurnTable {
        topology,
        down,
        order: Arc::new(OnceLock::new()),
        counts,
        repr: TurnTableRepr::V3(Box::new(v3)),
    });
    Ok(Loaded { table, meta })
}

pub(crate) fn build_order(topology: &Hierarchy) -> Result<Vec<u32>> {
    let n = topology.n_states();
    ensure!(topology.rank.len() == n, "rank length mismatch");
    let mut ord = vec![NONE; n];
    for (v, &r) in topology.rank.iter().enumerate() {
        ensure!((r as usize) < n, "rank {r} out of range (n={n})");
        ensure!(ord[r as usize] == NONE, "duplicate rank {r}");
        ord[r as usize] = v as u32;
    }
    Ok(ord)
}

pub(crate) fn ensure_order<'a>(topology: &Hierarchy, order: &'a OnceLock<Vec<u32>>) -> Result<&'a [u32]> {
    if let Some(existing) = order.get() {
        ensure!(existing.len() == topology.n_states(), "cached order length mismatch");
        return Ok(existing.as_slice());
    }
    let ord = build_order(topology)?;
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
            down: Some(down.clone()),
            order: ord,
        };
        load_inner(&valid_path, ctx(order_lazy.clone()), 0, false).unwrap();
        assert!(order_lazy.get().is_none(), "lazy load > deep_limit must not scan topology.rank");
        load_verified(&valid_path, &g, &id, h.clone(), Some(down.clone()), Arc::new(OnceLock::new())).unwrap();

        // 2. Corrupt weight (NaN): lazy path skips O(N) weight loop, while load_verified rejects it.
        assert!(!c.up_weights.is_empty(), "test graph must have upward entries");
        c.up_weights[0] = f32::NAN;
        let bad_w_path = dir.join("bad-weight.tt");
        write(&bad_w_path, &g, &id, &prof, &c, &json!({})).unwrap();
        load_inner(&bad_w_path, ctx(Arc::new(OnceLock::new())), 0, false).unwrap();
        assert!(load_inner(&bad_w_path, ctx(Arc::new(OnceLock::new())), 0, true).is_err());
        assert!(load_verified(&bad_w_path, &g, &id, h.clone(), Some(down.clone()), Arc::new(OnceLock::new())).is_err());

        // 3. Structural O(1) corruption (bad boundary offset) is ALWAYS caught even on lazy path.
        c.up_weights[0] = 1.0;
        let n = h.n_states();
        c.up_node_first[n] = c.up_node_first[n].wrapping_add(1);
        let bad_hdr_path = dir.join("bad-boundary.tt");
        write(&bad_hdr_path, &g, &id, &prof, &c, &json!({})).unwrap();
        assert!(load_inner(&bad_hdr_path, ctx(Arc::new(OnceLock::new())), 0, false).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swttch02_corrupt_file_rejection_never_panics() {
        let side = 6u32;
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| [-900_000_000 + (i % side) as i32 * 5_000, 380_000_000 + (i / side) as i32 * 5_000])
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
        let j = Junctions::of(&g);
        let ord = junction_order(
            &j,
            &OrderParams {
                leaf: 3,
                ..OrderParams::default()
            },
        );
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let id = h.id();
        let p = Params::builtin("safer", None).unwrap();
        let prof = turn_table::Profile::of(&g, "safer", &p).unwrap();

        let dir = std::env::temp_dir().join(format!("sw-tt-v2-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let valid_path = dir.join("valid-v2.tt");
        let opts = turn_table::StreamOptions {
            spill_parent: Some(&dir),
            existing_order: Some(&ord),
            format: turn_table::TtFormat::V2 { hot_min: 4 },
            ..Default::default()
        };
        let rep = turn_table::customize_to_file_with_options(&valid_path, &g, &h, &id, &prof, &opts, &json!({}), &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(rep.format, 2);
        assert!(rep.hot_count >= 2 && (rep.hot_count as usize) < h.n_states());

        // Valid file passes `load_verified` with `down = None` and leaves `order` untouched.
        let order_cell = Arc::new(OnceLock::new());
        let ok = load_verified(&valid_path, &g, &id, h.clone(), None, order_cell.clone()).unwrap();
        assert_eq!(ok.table.format_version(), 2);
        assert!(order_cell.get().is_none());

        // Extract raw sections to synthesize targeted corruption variants cleanly.
        let secs = MappedSections::open(&valid_path, MAGIC_V2).unwrap();
        let base_meta: Value = serde_json::from_slice(&secs.slice::<u8>("meta").unwrap()).unwrap();
        let base_gid = secs.slice::<u8>("graph_id").unwrap().to_vec();
        let base_hot_ranks = secs.slice::<u32>("hot_ranks").unwrap().to_vec();
        let base_hot_rank_pos = secs.slice::<u32>("hot_rank_pos").unwrap().to_vec();
        let base_block_off = secs.slice::<u64>("block_off").unwrap().to_vec();
        let base_rec_rel = secs.slice::<u32>("rec_rel").unwrap().to_vec();
        let base_records = secs.slice::<u8>("records").unwrap().to_vec();

        let write_variant = |name: &str,
                             magic: &[u8; 8],
                             meta: &Value,
                             hot_ranks: &[u32],
                             hot_rank_pos: &[u32],
                             block_off: &[u64],
                             rec_rel: &[u32],
                             records: &[u8]|
         -> std::path::PathBuf {
            let p = dir.join(format!("{name}.tt"));
            let meta_bytes = serde_json::to_vec(meta).unwrap();
            let mut w = crate::sections::Writer::staged(&p, magic, 7).unwrap();
            w.write("graph_id", &base_gid).unwrap();
            w.write("hot_ranks", bytemuck::cast_slice(hot_ranks)).unwrap();
            w.write("hot_rank_pos", bytemuck::cast_slice(hot_rank_pos)).unwrap();
            w.write("block_off", bytemuck::cast_slice(block_off)).unwrap();
            w.write("rec_rel", bytemuck::cast_slice(rec_rel)).unwrap();
            let rec_off = w.reserve_aligned("records", records.len() as u64, V2_PAGE_ALIGN as u64).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::FileExt::write_all_at(w.file(), records, rec_off).unwrap();
            #[cfg(not(unix))]
            {
                use std::io::{Seek, SeekFrom, Write};
                let mut f = w.file();
                f.seek(SeekFrom::Start(rec_off)).unwrap();
                f.write_all(records).unwrap();
            }
            w.write("meta", &meta_bytes).unwrap();
            w.commit().unwrap();
            p
        };

        let assert_rejected = |tag: &str, path: &Path| {
            let res = load_verified(path, &g, &id, h.clone(), None, Arc::new(OnceLock::new()));
            assert!(res.is_err(), "corrupt variant '{tag}' must be rejected");
        };

        // 1. Bad magic.
        let p = write_variant(
            "bad-magic",
            b"SWTTCH99",
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("bad-magic", &p);

        // 2. Wrong meta format version.
        let mut m = base_meta.clone();
        m["format"] = json!(1);
        let p = write_variant(
            "bad-format",
            MAGIC_V2,
            &m,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("bad-format", &p);

        // 3. Unaligned hot_bytes.
        let mut m = base_meta.clone();
        m["hot_bytes"] = json!(rep.hot_raw_bytes + 4);
        let p = write_variant(
            "unaligned-hot-bytes",
            MAGIC_V2,
            &m,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("unaligned-hot-bytes", &p);

        // 4. Unsorted hot_ranks.
        let mut hr = base_hot_ranks.clone();
        hr.swap(0, 1);
        let p = write_variant(
            "unsorted-hot-ranks",
            MAGIC_V2,
            &base_meta,
            &hr,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("unsorted-hot-ranks", &p);

        // 5. Duplicate hot_rank_pos.
        let mut hrp = base_hot_rank_pos.clone();
        hrp[1] = hrp[0];
        let p = write_variant(
            "dup-hot-rank-pos",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &hrp,
            &base_block_off,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("dup-hot-rank-pos", &p);

        // 6. Out-of-bounds block_off.
        let mut bo = base_block_off.clone();
        *bo.last_mut().unwrap() += 16;
        let p = write_variant(
            "oob-block-off",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &bo,
            &base_rec_rel,
            &base_records,
        );
        assert_rejected("oob-block-off", &p);

        // 7. Out-of-bounds rec_rel.
        let mut rr = base_rec_rel.clone();
        rr[1] = u32::MAX;
        let p = write_variant(
            "oob-rec-rel",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &rr,
            &base_records,
        );
        assert_rejected("oob-rec-rel", &p);

        // 8. Truncated hot record (shrink rec_rel[1] so pos 0 is cut short).
        let mut rr = base_rec_rel.clone();
        rr[1] = rr[1].saturating_sub(4).max(4);
        let p = write_variant(
            "trunc-hot-rec",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &rr,
            &base_records,
        );
        assert_rejected("trunc-hot-rec", &p);

        // 9. Truncated cold record (drop final byte of records and update sentinel).
        let mut recs = base_records.clone();
        recs.pop();
        let mut bo = base_block_off.clone();
        *bo.last_mut().unwrap() = recs.len() as u64;
        let p = write_variant(
            "trunc-cold-rec",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &bo,
            &base_rec_rel,
            &recs,
        );
        assert_rejected("trunc-cold-rec", &p);

        // 10. Non-zero padding between hot_raw_bytes..hot_bytes.
        if rep.hot_bytes > rep.hot_raw_bytes {
            let mut recs = base_records.clone();
            recs[rep.hot_raw_bytes as usize] = 0xAA;
            let p = write_variant(
                "nonzero-hot-pad",
                MAGIC_V2,
                &base_meta,
                &base_hot_ranks,
                &base_hot_rank_pos,
                &base_block_off,
                &base_rec_rel,
                &recs,
            );
            assert_rejected("nonzero-hot-pad", &p);
        }

        // 11. Wrong node_id at pos 0.
        let mut recs = base_records.clone();
        let bad_node = (g.n_nodes() as u32) + 5;
        recs[0..4].copy_from_slice(&bad_node.to_le_bytes());
        let p = write_variant(
            "bad-node-id",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &recs,
        );
        assert_rejected("bad-node-id", &p);

        // 12. NaN inside hot t_star at pos 0 (byte offset 12 if no parent_inline/large_counts).
        let mut recs = base_records.clone();
        // Pos 0 is root (parent_pos == NONE, small deg) so t_star starts at byte 12.
        recs[12..16].copy_from_slice(&f32::NAN.to_le_bytes());
        let p = write_variant(
            "nan-t-star",
            MAGIC_V2,
            &base_meta,
            &base_hot_ranks,
            &base_hot_rank_pos,
            &base_block_off,
            &base_rec_rel,
            &recs,
        );
        assert_rejected("nan-t-star", &p);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lazy-loaded (`>1M`-node path, `deep_limit = 0, force_deep = false`) corrupt
    /// `SWTTCH02` files must never panic or hang during `Query::route`,
    /// `SharedForwardQuery`, `TurnTableTargetSelection::new`, or `TurnTableRphastQuery`.
    #[test]
    fn lazy_v2_corrupt_records_never_panic_or_hang() {
        use super::super::customize::{StreamOptions, customize_to_file_with_options};
        use super::super::{MatrixCell, Query, QueryResult, SharedForwardQuery, TtFormat, TurnTableRphastQuery, TurnTableTargetSelection};
        use crate::cost::{Metric, Params};
        use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order};
        use crate::kinds::N_TURN_BAN;
        use crate::search::SearchControl;
        use crate::test_support::{Network, at};

        // 5x5 grid with a P-turn loop so both hot and cold records + loop entries exist.
        let side = 5u32;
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
        // Add a self-loop on node 0 so it becomes a loop-bearing cold record.
        let p0 = nodes[0];
        let sl = net.edge(0, 0);
        sl.shape = vec![p0, [p0[0] - 500, p0[1]], [p0[0] - 500, p0[1] - 500], p0];
        let mut g = net.build();
        let mut flags = g.node_flags.to_vec();
        flags[6] |= u32::from(N_TURN_BAN);
        g.node_flags = Box::leak(flags.into_boxed_slice());
        let arcs6 = g.out_arcs(6);
        g.turn_bans = Box::leak(vec![[arcs6[0] ^ 1, arcs6[1]]].into_boxed_slice());
        g.graph_id = crate::graph::compute_graph_id(&g);

        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
        let h = Arc::new(junction_hierarchy(&j, &ord).unwrap());
        let id = h.id();
        let params = Params::builtin("direct", None).unwrap();
        let prof = Profile::of(&g, "direct", &params).unwrap();
        let dir = std::env::temp_dir().join(format!("sw-v2-lazy-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base_path = dir.join("base.tt");
        let opts = StreamOptions {
            perfect_prune: true,
            format: TtFormat::V2 { hot_min: 5 },
            ..Default::default()
        };
        customize_to_file_with_options(&base_path, &g, &h, &id, &prof, &opts, &serde_json::json!({}), &|| false)
            .unwrap()
            .unwrap();

        let secs = MappedSections::open(&base_path, MAGIC_V2).unwrap();
        let base_meta = secs.get("meta").unwrap().to_vec();
        let base_hot_ranks: Vec<u32> = secs.get_pod("hot_ranks").unwrap().to_vec();
        let base_hot_rank_pos: Vec<u32> = secs.get_pod("hot_rank_pos").unwrap().to_vec();
        let base_block_off: Vec<u64> = secs.get_pod("block_off").unwrap().to_vec();
        let base_rec_rel: Vec<u32> = secs.get_pod("rec_rel").unwrap().to_vec();
        let base_records = secs.get("records").unwrap().to_vec();
        let base_loaded = load_verified(&base_path, &g, &id, Arc::clone(&h), None, Arc::new(OnceLock::new())).unwrap();
        let base_v2 = base_loaded.table.v2().unwrap();
        let hot_count = base_v2.hot_count;
        let n = base_v2.n;
        assert!(hot_count >= 2 && hot_count < n, "need both hot and cold records");

        let write_mutated_full = |tag: &str, meta_bytes: &[u8], block_off: &[u64], rec_rel: &[u32], recs: &[u8]| {
            let p = dir.join(format!("{tag}.tt"));
            let mut w = crate::sections::Writer::staged(&p, MAGIC_V2, 7).unwrap();
            w.write("graph_id", &g.graph_id).unwrap();
            w.write("hot_ranks", bytemuck::cast_slice(&base_hot_ranks)).unwrap();
            w.write("hot_rank_pos", bytemuck::cast_slice(&base_hot_rank_pos)).unwrap();
            w.write("block_off", bytemuck::cast_slice(block_off)).unwrap();
            w.write("rec_rel", bytemuck::cast_slice(rec_rel)).unwrap();
            let rec_off = w.reserve_aligned("records", recs.len() as u64, V2_PAGE_ALIGN as u64).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::FileExt::write_all_at(w.file(), recs, rec_off).unwrap();
            #[cfg(not(unix))]
            {
                use std::io::{Seek, SeekFrom, Write};
                let mut f = w.file();
                f.seek(SeekFrom::Start(rec_off)).unwrap();
                f.write_all(recs).unwrap();
            }
            w.write("meta", meta_bytes).unwrap();
            w.commit().unwrap();
            p
        };
        let write_mutated_with_index =
            |tag: &str, block_off: &[u64], rec_rel: &[u32], recs: &[u8]| write_mutated_full(tag, &base_meta, block_off, rec_rel, recs);
        let write_mutated = |tag: &str, recs: &[u8]| write_mutated_with_index(tag, &base_block_off, &base_rec_rel, recs);

        let snap_for_pos = |pos: u32| -> crate::search::Snap {
            let nid = base_v2.record_node_id(pos).unwrap();
            let de = g.out_arcs(nid).first().copied().expect("connected node has outgoing arc");
            at(&g, de / 2, 0.0)
        };

        let exercise_lazy = |tag: &str, path: &Path, focus_pos: Option<u32>| {
            let ctx = LoadContext {
                g: &g,
                hierarchy_id: &id,
                topology: Arc::clone(&h),
                down: None,
                order: Arc::new(OnceLock::new()),
            };
            let loaded = load_inner(path, ctx, 0, false).expect("lazy load skips deep scan");
            let tt = loaded.table;
            let m = Metric::lazy(&g, params.clone()).with_turn_table(Some(Arc::clone(&tt)));
            let ctrl = SearchControl::unlimited();
            let mut snaps: Vec<_> = (0..g.n_edges() as u32).step_by(3).map(|e| at(&g, e, 0.5)).collect();
            if let Some(pos) = focus_pos {
                snaps.insert(0, snap_for_pos(pos));
            }
            let mut q = Query::default();
            let mut saw_fallback = false;
            for (i, a) in snaps.iter().enumerate() {
                for b in snaps.iter().skip(i + 1).take(4) {
                    let res = q.route(&tt, &g, &m, a, b, &ctrl);
                    if matches!(res, QueryResult::Fallback { .. }) {
                        saw_fallback = true;
                    }
                }
            }
            let mut sh = SharedForwardQuery::default();
            let mut cells = vec![MatrixCell::Unreachable; snaps.len()];
            let _ = sh.one_to_many(&tt, &g, &m, &snaps[0], &snaps, &ctrl, &mut cells);
            let _ = sh.many_to_one(&tt, &g, &m, &snaps, &snaps[0], &ctrl, &mut cells);
            let sel = TurnTableTargetSelection::new(&tt, &g, &m, &snaps, &ctrl).expect("no panic/hang in TargetSelection");
            let mut rp = TurnTableRphastQuery::default();
            let mut costs = vec![0.0f32; snaps.len()];
            let _ = rp.one_to_many(&tt, &g, &m, &sel, &snaps[0], &ctrl, &mut cells);
            rp.one_to_many_costs(&tt, &g, &m, &sel, &snaps[0], &mut costs);
            assert!(
                saw_fallback || sel.n_selected_nodes() == 0,
                "corrupt case '{tag}' must be detected (fallback) rather than silently skipped"
            );
        };

        // Case 1: Hot record `parent_pos >= x_pos` (self-loop in up_head_pos[live_up - 1]).
        {
            let mut recs = base_records.clone();
            let pos = 1u32;
            let (s, e) = base_v2.record_range(pos);
            let hv = base_v2.hot_climb(pos).unwrap();
            assert!(hv.live_up > 0, "pos 1 must have live_up > 0");
            let off = hv.up_head_pos.as_ptr() as usize - base_v2.records.as_ptr() as usize + (hv.live_up - 1) * 4;
            assert!(off + 4 <= e && off >= s);
            recs[off..off + 4].copy_from_slice(&pos.to_le_bytes());
            let p = write_mutated("hot-parent-cycle", &recs);
            exercise_lazy("hot-parent-cycle", &p, Some(pos));
        }

        // Case 2: Cold record `FLAG_PARENT_INLINE` with `parent_pos == x_pos` (self-loop).
        {
            let mut recs = base_records.clone();
            let pos = hot_count as u32;
            let (s, e) = base_v2.record_range(pos);
            assert!(e - s >= 10, "cold record must be at least 10 bytes");
            recs[s + 4] |= v2::FLAG_PARENT_INLINE;
            recs[s + 6..s + 10].copy_from_slice(&pos.to_le_bytes());
            let p = write_mutated("cold-parent-cycle", &recs);
            exercise_lazy("cold-parent-cycle", &p, Some(pos));
        }

        // Case 3: Hot record with mismatched `arc_lens` sum (`!= tot_up`).
        {
            let mut recs = base_records.clone();
            let pos = 1u32;
            let hv = base_v2.hot_climb(pos).unwrap();
            assert!(hv.live_up > 0);
            let off = hv.arc_lens.as_ptr() as usize - base_v2.records.as_ptr() as usize;
            recs[off] = 0xEE; // 14 up + 14 down != header tot_up/tot_dn
            let p = write_mutated("hot-bad-arclens", &recs);
            exercise_lazy("hot-bad-arclens", &p, Some(pos));
        }

        // Case 4: Out-of-range `node_id >= g.n_nodes()` on both hot & cold records.
        {
            let mut recs = base_records.clone();
            let bad_nid = (g.n_nodes() as u32) + 99;
            for pos in [1u32, hot_count as u32, (n - 1) as u32] {
                let (s, _) = base_v2.record_range(pos);
                recs[s..s + 4].copy_from_slice(&bad_nid.to_le_bytes());
            }
            let p = write_mutated("oob-node-id", &recs);
            exercise_lazy("oob-node-id", &p, Some(hot_count as u32));
        }

        // Case 5: Corrupt out-of-range port bytes (`0x7F` / high port >= deg) on hot & cold records.
        {
            let mut recs = base_records.clone();
            let mut mutated_hot = None;
            for pos in 1..hot_count as u32 {
                if let Some(hv) = base_v2.hot_climb(pos)
                    && !hv.up_ports.is_empty()
                {
                    let off = hv.up_ports.as_ptr() as usize - base_v2.records.as_ptr() as usize;
                    recs[off] = 0x7F;
                    mutated_hot = Some(pos);
                    break;
                }
            }
            let mut cbuf = v2::ColdClimbBuf::default();
            let mut mutated_cold = None;
            for pos in hot_count as u32..n as u32 {
                if let Some(cv) = base_v2.cold_climb(pos, &mut cbuf)
                    && !cv.up_ports.is_empty()
                {
                    let off = cv.up_ports.as_ptr() as usize - base_v2.records.as_ptr() as usize;
                    recs[off] = 0x7F;
                    mutated_cold = Some(pos);
                    break;
                }
            }
            assert!(mutated_hot.is_some() && mutated_cold.is_some(), "must mutate both hot and cold ports");
            let p = write_mutated("oob-arc-ports", &recs);
            exercise_lazy("oob-arc-ports", &p, mutated_cold);
        }

        // Case 6: Out-of-range loop ports (`p = 14, q = 14 >= deg`) on a cold record.
        {
            assert!(n <= v2::V2_BLOCK_SIZE, "test graph fits in a single record block");
            let pos = hot_count as u32;
            assert!((pos as usize) + 1 < n, "need a witness pos > cold pos");
            let (s, e) = base_v2.record_range(pos);
            let mut dec = v2::ColdRecordDecoded::default();
            v2::decode_cold_record(pos, &base_records[s..e], &mut dec).unwrap();
            let mut arcs = Vec::with_capacity(dec.up_head_pos.len());
            let mut up_entries = Vec::with_capacity(dec.up_weights.len());
            let mut dn_entries = Vec::with_capacity(dec.dn_weights.len());
            let (mut up_lo, mut dn_lo) = (0usize, 0usize);
            for (idx, &y_pos) in dec.up_head_pos.iter().enumerate() {
                let (uc, dc) = dec.arc_lens[idx];
                arcs.push(v2::V2ArcRange {
                    y_pos,
                    up_lo,
                    up_hi: up_lo + uc,
                    dn_lo,
                    dn_hi: dn_lo + dc,
                });
                up_lo += uc;
                dn_lo += dc;
            }
            for i in 0..dec.up_weights.len() {
                let (a, b, _) = dec.up_ports[i];
                up_entries.push(v2::V2Entry {
                    a,
                    b,
                    w: dec.up_weights[i],
                    mid_pos: dec.up_mids[i],
                });
            }
            for i in 0..dec.dn_weights.len() {
                let (a, b, _) = dec.dn_ports[i];
                dn_entries.push(v2::V2Entry {
                    a,
                    b,
                    w: dec.dn_weights[i],
                    mid_pos: dec.dn_mids[i],
                });
            }
            let sentinel_w = 12345.0f32;
            let raw_loops = vec![super::LoopEntry { p: 0, q: 0, w: sentinel_w }];
            let raw_loop_wits = vec![pos + 1];
            let mut new_rec = Vec::new();
            v2::encode_cold_record(
                pos,
                dec.node_id,
                dec.deg,
                dec.parent_pos,
                &arcs,
                &up_entries,
                &dn_entries,
                &raw_loops,
                &raw_loop_wits,
                &mut new_rec,
            )
            .unwrap();
            // Locate the encoded compact loop `[p|q<<4 = 0x00, sentinel_w_le_bytes]` and corrupt `(p, q)` to `(14, 14) >= deg`.
            let mut needle = [0u8; 5];
            needle[1..5].copy_from_slice(&sentinel_w.to_le_bytes());
            let loop_pq_off = new_rec.windows(5).rposition(|w| w == needle).expect("encoded loop entry must be present");
            new_rec[loop_pq_off] = 0xEE;
            let mut recs = Vec::with_capacity(base_records.len() + new_rec.len());
            recs.extend_from_slice(&base_records[..s]);
            recs.extend_from_slice(&new_rec);
            recs.extend_from_slice(&base_records[e..]);
            let delta = new_rec.len() as isize - (e - s) as isize;
            let mut rec_rel = base_rec_rel.clone();
            for rel in &mut rec_rel[(pos as usize + 1)..] {
                *rel = (*rel as isize + delta) as u32;
            }
            let mut block_off = base_block_off.clone();
            block_off[1] = (block_off[1] as isize + delta) as u64;
            let p = write_mutated_with_index("oob-cold-loop-ports", &block_off, &rec_rel, &recs);
            exercise_lazy("oob-cold-loop-ports", &p, Some(pos));
        }

        // Case 7: Corrupt header `deg` mismatch on cold seed record.
        {
            let mut recs = base_records.clone();
            let pos = (n - 1) as u32;
            let (s, _) = base_v2.record_range(pos);
            let orig_deg = (recs[s + 4] & 0x07) as u16;
            let bad_deg = if orig_deg == 1 { 2u8 } else { 1u8 };
            recs[s + 4] = (recs[s + 4] & !0x07) | bad_deg;
            let p = write_mutated("bad-header-deg", &recs);
            exercise_lazy("bad-header-deg", &p, Some(pos));
        }

        // Case 8a: Hot `tot_up == 0` record (`pos == 0`) with valid framing & inflated `deg`,
        // verifying `TurnTableRphastQuery` rejects `d != f_deg` before skipping `tot_up == 0`
        // rather than panicking in `sweep_down`.
        {
            let pos = 0u32;
            let (s, e) = base_v2.record_range(pos);
            assert_eq!(s, 0);
            let hv = base_v2.hot_climb(pos).unwrap();
            assert_eq!(hv.tot_up, 0, "root pos 0 must have tot_up == 0");
            let inflated_deg = hv.deg + 1;
            let fake_t_star = vec![0.0f32; inflated_deg * inflated_deg];
            let mut new_rec = Vec::new();
            v2::encode_hot_record(pos, hv.node_id, inflated_deg, NONE, &fake_t_star, &[], &[], &[], &[], &[], &mut new_rec).unwrap();
            let delta = new_rec.len() as isize - (e - s) as isize;
            let new_hot_raw = (base_v2.hot_raw_bytes as isize + delta) as usize;
            assert!(new_hot_raw <= base_v2.hot_bytes, "inflated root fits in hot page padding");
            let mut recs = base_records.clone();
            // Splice `new_rec` into the hot prefix and preserve `hot_bytes` / cold offsets.
            let mut hot_prefix = Vec::with_capacity(base_v2.hot_bytes);
            hot_prefix.extend_from_slice(&new_rec);
            hot_prefix.extend_from_slice(&base_records[e..base_v2.hot_raw_bytes]);
            hot_prefix.resize(base_v2.hot_bytes, 0);
            recs[..base_v2.hot_bytes].copy_from_slice(&hot_prefix);
            let mut rec_rel = base_rec_rel.clone();
            for rel in &mut rec_rel[1..hot_count] {
                *rel = (*rel as isize + delta) as u32;
            }
            let mut meta_val: Value = serde_json::from_slice(&base_meta).unwrap();
            meta_val["hot_raw_bytes"] = serde_json::json!(new_hot_raw);
            let meta_bytes = serde_json::to_vec(&meta_val).unwrap();
            let p = write_mutated_full("hot-tot-up-zero-inflated-deg", &meta_bytes, &base_block_off, &rec_rel, &recs);
            exercise_lazy("hot-tot-up-zero-inflated-deg", &p, Some(pos));

            // Specifically assert `TurnTableRphastQuery` returns clean fallback / INF when seeded at pos 0.
            let ctx = LoadContext {
                g: &g,
                hierarchy_id: &id,
                topology: Arc::clone(&h),
                down: None,
                order: Arc::new(OnceLock::new()),
            };
            let tt = load_inner(&p, ctx, 0, false).unwrap().table;
            let m = Metric::lazy(&g, params.clone()).with_turn_table(Some(Arc::clone(&tt)));
            let ctrl = SearchControl::unlimited();
            let src = snap_for_pos(pos);
            let dsts: Vec<_> = (0..g.n_edges() as u32).step_by(4).map(|ed| at(&g, ed, 0.5)).collect();
            let sel = TurnTableTargetSelection::new(&tt, &g, &m, &dsts, &ctrl).unwrap();
            let mut rp = TurnTableRphastQuery::default();
            let mut cells = vec![MatrixCell::Unreachable; dsts.len()];
            rp.one_to_many(&tt, &g, &m, &sel, &src, &ctrl, &mut cells).unwrap();
            assert!(
                cells.iter().all(|c| matches!(c, MatrixCell::Fallback(_))),
                "hot tot_up==0 inflated deg must produce clean RPHAST fallback: {cells:?}"
            );
            let mut costs = vec![0.0f32; dsts.len()];
            rp.one_to_many_costs(&tt, &g, &m, &sel, &src, &mut costs);
            assert!(costs.iter().all(|c| !c.is_finite()), "hot tot_up==0 inflated deg must produce INF costs");
        }

        // Case 8b: Cold `tot_up == 0` record with valid framing & inflated `deg`,
        // verifying `TurnTableRphastQuery` rejects `d != cold_rec.deg || d != f_deg`
        // before skipping `tot_up == 0`.
        {
            let pos = hot_count as u32;
            let (s, e) = base_v2.record_range(pos);
            let mut dec = v2::ColdRecordDecoded::default();
            v2::decode_cold_record(pos, &base_records[s..e], &mut dec).unwrap();
            let inflated_deg = dec.deg + 1;
            let mut new_rec = Vec::new();
            v2::encode_cold_record(pos, dec.node_id, inflated_deg, NONE, &[], &[], &[], &[], &[], &mut new_rec).unwrap();
            let mut recs = Vec::with_capacity(base_records.len() + new_rec.len());
            recs.extend_from_slice(&base_records[..s]);
            recs.extend_from_slice(&new_rec);
            recs.extend_from_slice(&base_records[e..]);
            let delta = new_rec.len() as isize - (e - s) as isize;
            let mut rec_rel = base_rec_rel.clone();
            for rel in &mut rec_rel[(pos as usize + 1)..] {
                *rel = (*rel as isize + delta) as u32;
            }
            let mut block_off = base_block_off.clone();
            block_off[1] = (block_off[1] as isize + delta) as u64;
            let p = write_mutated_with_index("cold-tot-up-zero-inflated-deg", &block_off, &rec_rel, &recs);
            exercise_lazy("cold-tot-up-zero-inflated-deg", &p, Some(pos));

            let ctx = LoadContext {
                g: &g,
                hierarchy_id: &id,
                topology: Arc::clone(&h),
                down: None,
                order: Arc::new(OnceLock::new()),
            };
            let tt = load_inner(&p, ctx, 0, false).unwrap().table;
            let m = Metric::lazy(&g, params.clone()).with_turn_table(Some(Arc::clone(&tt)));
            let ctrl = SearchControl::unlimited();
            let src = snap_for_pos(pos);
            let dsts: Vec<_> = (0..g.n_edges() as u32).step_by(4).map(|ed| at(&g, ed, 0.5)).collect();
            let sel = TurnTableTargetSelection::new(&tt, &g, &m, &dsts, &ctrl).unwrap();
            let mut rp = TurnTableRphastQuery::default();
            let mut cells = vec![MatrixCell::Unreachable; dsts.len()];
            rp.one_to_many(&tt, &g, &m, &sel, &src, &ctrl, &mut cells).unwrap();
            assert!(
                cells.iter().all(|c| matches!(c, MatrixCell::Fallback(_))),
                "cold tot_up==0 inflated deg must produce clean RPHAST fallback: {cells:?}"
            );
            let mut costs = vec![0.0f32; dsts.len()];
            rp.one_to_many_costs(&tt, &g, &m, &sel, &src, &mut costs);
            assert!(costs.iter().all(|c| !c.is_finite()), "cold tot_up==0 inflated deg must produce INF costs");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
