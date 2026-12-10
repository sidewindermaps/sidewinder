//! Disk serialization and memory-mapped loading for `SWTTCH01` sidecars.

use super::super::weights::stamp_of;
use super::super::{Down, Hierarchy};
use super::{Customized, FORMAT, LoopEntry, MAGIC, Profile, TurnTable};
use crate::graph::Graph;
use crate::sections::MappedSections;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Writes a customized turn-table CCH sidecar atomically; returns file bytes.
pub fn write(path: &Path, g: &Graph, hierarchy_id: &str, profile: &Profile, c: &Customized, meta: &Value) -> Result<u64> {
    let mut meta = meta.clone();
    meta["format"] = FORMAT.into();
    meta["profile"] = profile.name.clone().into();
    meta["key"] = profile.key();
    meta["key_hash"] = profile.key_hash().into();
    meta["stamp"] = stamp_of(g, hierarchy_id);
    meta["junctions"] = (c.up_node_first.len().saturating_sub(1)).into();
    meta["arcs"] = c.up_arc_len.len().into();
    meta["counts"] = serde_json::to_value(c.counts)?;
    let meta = serde_json::to_vec(&meta)?;

    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".partial");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);

    let secs: [(&str, &[u8]); 17] = [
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
    ];
    let mut w = crate::sections::Writer::new(&tmp, MAGIC, secs.len() + 1)?;
    for (name, bytes) in secs {
        w.write(name, bytes)?;
    }
    w.write("meta", &meta)?;
    let size = w.finish()?;
    std::fs::rename(&tmp, path).with_context(|| format!("moving {} into place", path.display()))?;
    Ok(size)
}

/// A mapped turn-table CCH file with its validated metadata.
pub struct Loaded {
    pub table: Arc<TurnTable>,
    pub meta: Value,
}

/// Maps and validates a `SWTTCH01` sidecar against `g`, `hierarchy_id`, and `topology`.
pub fn load(path: &Path, g: &Graph, hierarchy_id: &str, topology: Arc<Hierarchy>, down: Arc<Down>, order: Arc<OnceLock<Vec<u32>>>) -> Result<Loaded> {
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
            && loop_first.len() == loop_nodes.len() + 1
            && loop_first[0] == 0
            && loop_first[loop_nodes.len()] as usize == loop_entries.len(),
        "{}: invalid loop section sizes",
        path.display()
    );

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
