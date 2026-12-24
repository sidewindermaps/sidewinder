//! Street-character sidecars (`.swmap.char`, magic `SWCHAR01`): sparse
//! rank/select 4-bit per-channel edge scores for urban character and waterfront
//! routing.
//!
//! Only edges with at least one non-zero channel score occupy space in `values`,
//! indexed in O(1) via a 1-bit occupancy bitmap (`active_bits`) and a 512-edge
//! cumulative popcount directory (`rank_dir`). Non-character queries never touch
//! these pages.

use super::Graph;
use super::areas::read_graph_id;
use super::load::DEEP_VERIFY_EDGE_LIMIT;
use crate::sections::{self, MappedSections};
use crate::sha256;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Street-character sidecar magic (`.swmap.char`).
pub const CHAR_MAGIC: &[u8; 8] = b"SWCHAR01";
/// Street-character sidecar format version.
pub const CHAR_FORMAT: u32 = 1;

/// Number of built-in canonical character channels (`0..CHAR_CHANNELS`).
pub const CHAR_CHANNELS: usize = 6;
/// Built-in channel 0: active commercial and lively urban streets.
pub const CH_VIBRANT: usize = 0;
/// Built-in channel 1: independent creative, DIY, and local-venue corridors.
pub const CH_INDIE: usize = 1;
/// Built-in channel 2: bars, breweries, music venues, clubs, and late-night corridors.
pub const CH_NIGHTLIFE: usize = 2;
/// Built-in channel 3: restaurant rows, cafes, bakeries, and food markets.
pub const CH_FOOD: usize = 3;
/// Built-in channel 4: museums, galleries, theaters, libraries, and heritage streets.
pub const CH_CULTURE: usize = 4;
/// Built-in channel 5: walkable/bikeable promenades and streets facing water.
pub const CH_WATERFRONT: usize = 5;

/// Maximum total channels per `.char` file (6 built-in + up to 10 custom).
pub const MAX_CHAR_CHANNELS: usize = 16;

/// Canonical names of the built-in character channels, indexed by `CH_*`.
pub const CHAR_CHANNEL_NAMES: [&str; CHAR_CHANNELS] = ["vibrant", "indie", "nightlife", "food", "culture", "waterfront"];

/// Reserved non-character names that cannot be used as custom channel IDs.
pub const RESERVED_CHANNEL_NAMES: &[&str] = &[
    "all",
    "budget",
    "busy",
    "comfort",
    "custom",
    "default",
    "direct",
    "explore",
    "flat",
    "green",
    "highlights",
    "lively",
    "mode",
    "none",
    "parks",
    "preferences",
    "profile",
    "quiet",
    "safer",
    "scenic",
    "sights",
    "trendy",
];

/// Returns the built-in channel index (`0..CHAR_CHANNELS`) for a canonical name.
pub fn builtin_channel_index(name: &str) -> Option<u8> {
    CHAR_CHANNEL_NAMES.iter().position(|&c| c == name).map(|i| i as u8)
}

/// Whether `name` has valid channel identifier syntax: 1..=32 lowercase ASCII
/// bytes in `[a-z0-9_-]` starting with an ASCII lowercase letter (`[a-z]`).
pub fn is_valid_channel_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Validates a channel name for custom import or `SWCHAR01` metadata.
/// Built-in channel names are accepted; reserved non-character names are rejected.
pub fn validate_channel_name(name: &str) -> Result<()> {
    ensure!(
        is_valid_channel_name(name),
        "invalid channel name {name:?}: must be 1..=32 lowercase ASCII [a-z0-9_-] starting with [a-z]"
    );
    ensure!(
        !RESERVED_CHANNEL_NAMES.contains(&name),
        "channel name {name:?} is reserved and cannot be used as a character channel"
    );
    Ok(())
}

/// Metadata entry for one channel stored in the `SWCHAR01` `channels` section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMeta {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<u8>,
}

impl ChannelMeta {
    /// Creates metadata for a built-in canonical channel (`0..CHAR_CHANNELS`).
    pub fn builtin(idx: usize) -> Self {
        Self {
            id: CHAR_CHANNEL_NAMES[idx].to_string(),
            builtin: Some(idx as u8),
        }
    }

    /// Creates metadata for a custom channel (or built-in if `id` matches one).
    pub fn named(id: impl Into<String>) -> Self {
        let id = id.into();
        let builtin = builtin_channel_index(&id);
        Self { id, builtin }
    }
}

/// Loaded, validated `SWCHAR01` street-character sidecar attached to a [`Graph`].
#[derive(Clone, Debug)]
pub struct CharacterData {
    /// 16-byte SHA-256 content digest over `(channels, active_bits, values[, tod_periods])`.
    pub char_id: [u8; 16],
    /// Ordered channel descriptors (`1..=MAX_CHAR_CHANNELS`).
    pub channels: Arc<[ChannelMeta]>,
    /// O(1) mapping from canonical built-in index (`CH_*`) to its slot in `values`.
    pub builtin_slots: [Option<u8>; CHAR_CHANNELS],
    /// Bytes per active edge in `values`: `channels.len().div_ceil(2)`.
    pub stride: usize,
    /// Total active edges (`*rank_dir.last()`).
    pub n_active: usize,
    /// 1-bit occupancy bitmap (`len == n_edges.div_ceil(64)`).
    pub active_bits: &'static [u64],
    /// Cumulative popcount before each 512-edge superblock (`len == n_edges.div_ceil(512) + 1`).
    pub rank_dir: &'static [u32],
    /// Packed 4-bit nibbles (`0..=15`) per active edge (`len == n_active * stride`).
    pub values: &'static [u8],
    /// Optional packed 4-bit time-of-day period activity (`[morning, day, evening, late]`,
    /// 2 bytes per active edge: `len == 0` when absent or `n_active * 2`).
    pub tod_periods: &'static [u8],
    /// Raw JSON metadata bytes from the `meta` section.
    pub meta: &'static [u8],
}

impl CharacterData {
    /// Parses the sidecar's JSON metadata.
    pub fn meta_json(&self) -> serde_json::Value {
        serde_json::from_slice(self.meta).unwrap_or(serde_json::Value::Null)
    }

    /// Lowercase 32-character hex `char_id`.
    pub fn char_id_hex(&self) -> String {
        sha256::hex(&self.char_id)
    }
}

/// Sections carried by a street-character sidecar (`.swmap.char`).
#[derive(Clone, Copy)]
pub struct CharacterPayload<'a> {
    pub channels: &'a [ChannelMeta],
    pub active_bits: &'a [u64],
    pub rank_dir: &'a [u32],
    pub values: &'a [u8],
    /// Optional packed 4-bit time-of-day periods (`&[]` when omitted, else `n_active * 2` bytes).
    pub tod_periods: &'a [u8],
    pub meta: &'a serde_json::Value,
}

/// Path of the street-character sidecar beside a graph (`<graph>.char`).
pub fn char_path(graph: &Path) -> PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".char");
    PathBuf::from(p)
}

/// Computes the canonical 16-byte SHA-256 prefix `char_id` over
/// `(channels, active_bits, values)`.
pub fn compute_char_id(channels_json: &[u8], active_bits: &[u64], values: &[u8]) -> [u8; 16] {
    compute_char_id_with_tod(channels_json, active_bits, values, &[])
}

/// Computes the canonical 16-byte SHA-256 prefix `char_id` over
/// `(channels, active_bits, values)` and, when non-empty, `tod_periods`.
///
/// Produces the exact same digest as [`compute_char_id`] when `tod_periods` is empty.
pub fn compute_char_id_with_tod(channels_json: &[u8], active_bits: &[u64], values: &[u8], tod_periods: &[u8]) -> [u8; 16] {
    let full = if tod_periods.is_empty() {
        let parts: [(&str, &[u8]); 3] = [
            ("channels", channels_json),
            ("active_bits", bytemuck::cast_slice(active_bits)),
            ("values", values),
        ];
        sha256::chunked_digest(b"sidewinder:char_id:v1\0", &parts)
    } else {
        let parts: [(&str, &[u8]); 4] = [
            ("channels", channels_json),
            ("active_bits", bytemuck::cast_slice(active_bits)),
            ("values", values),
            ("tod_periods", tod_periods),
        ];
        sha256::chunked_digest(b"sidewinder:char_id:v1\0", &parts)
    };
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

/// Builds the 512-edge superblock cumulative popcount directory (`rank_dir`)
/// from `active_bits` for `n_edges` stretches.
///
/// The returned vector has length `n_edges.div_ceil(512) + 1`, with
/// `rank_dir[0] == 0` and `*rank_dir.last().unwrap() == n_active`.
pub fn build_rank_dir(active_bits: &[u64], n_edges: usize) -> Result<Vec<u32>> {
    let expected_words = n_edges.div_ceil(64);
    ensure!(
        active_bits.len() == expected_words,
        "active_bits length {} != expected {expected_words} for {n_edges} edges",
        active_bits.len()
    );
    if n_edges > 0 {
        let rem = n_edges & 63;
        if rem != 0 {
            let pad_mask = !((1u64 << rem) - 1);
            ensure!(
                active_bits[expected_words - 1] & pad_mask == 0,
                "active_bits has non-zero padding bits past edge {n_edges}"
            );
        }
    }
    let n_blocks = n_edges.div_ceil(512);
    let mut rank_dir = Vec::with_capacity(n_blocks + 1);
    let mut acc: u64 = 0;
    rank_dir.push(0);
    for block in 0..n_blocks {
        let start = block * 8;
        let end = (start + 8).min(active_bits.len());
        for &w in &active_bits[start..end] {
            acc += u64::from(w.count_ones());
        }
        rank_dir.push(u32::try_from(acc).context("active edge count overflows u32")?);
    }
    Ok(rank_dir)
}

/// Validates channel metadata and computes the O(1) built-in slot table.
pub fn validate_channels(channels: &[ChannelMeta]) -> Result<[Option<u8>; CHAR_CHANNELS]> {
    ensure!(
        (1..=MAX_CHAR_CHANNELS).contains(&channels.len()),
        "channel count {} out of range (expected 1..={MAX_CHAR_CHANNELS})",
        channels.len()
    );
    let mut seen_names = HashSet::with_capacity(channels.len());
    let mut builtin_slots = [None; CHAR_CHANNELS];
    for (slot, ch) in channels.iter().enumerate() {
        validate_channel_name(&ch.id)?;
        ensure!(seen_names.insert(ch.id.as_str()), "duplicate channel name {:?}", ch.id);
        let expected_builtin = builtin_channel_index(&ch.id);
        match (ch.builtin, expected_builtin) {
            (Some(b), Some(exp)) => {
                ensure!(b == exp, "channel {:?} has builtin index {b}, expected {exp}", ch.id);
                ensure!(builtin_slots[b as usize].is_none(), "duplicate builtin channel index {b}");
                builtin_slots[b as usize] = Some(slot as u8);
            }
            (Some(b), None) => {
                bail!("channel {:?} claims builtin index {b} but is not a built-in channel", ch.id);
            }
            (None, Some(exp)) => {
                bail!("built-in channel {:?} is missing builtin index {exp}", ch.id);
            }
            (None, None) => {}
        }
    }
    Ok(builtin_slots)
}

fn validate_bitmap_and_values(active_bits: &[u64], rank_dir: &[u32], values: &[u8], n_channels: usize, n_edges: Option<usize>, deep: bool) -> Result<usize> {
    if let Some(ne) = n_edges {
        let expected_words = ne.div_ceil(64);
        ensure!(
            active_bits.len() == expected_words,
            "active_bits length {} does not match {} edges (expected {expected_words} words)",
            active_bits.len(),
            ne
        );
        if ne > 0 {
            let rem = ne & 63;
            if rem != 0 {
                let pad_mask = !((1u64 << rem) - 1);
                ensure!(
                    active_bits[expected_words - 1] & pad_mask == 0,
                    "active_bits has non-zero padding bits past edge {ne}"
                );
            }
        }
    }
    let n_blocks = active_bits.len().div_ceil(8);
    let expected_rank_len = n_blocks + 1;
    ensure!(
        rank_dir.len() == expected_rank_len,
        "rank_dir length {} != expected {expected_rank_len}",
        rank_dir.len()
    );
    ensure!(rank_dir[0] == 0, "rank_dir[0] must be 0, found {}", rank_dir[0]);
    let n_active = *rank_dir.last().unwrap() as usize;
    if let Some(ne) = n_edges {
        ensure!(n_active <= ne, "rank_dir total active {n_active} exceeds {ne} edges");
    }
    let stride = n_channels.div_ceil(2);
    let expected_values_len = n_active.checked_mul(stride).context("values byte length overflows")?;
    ensure!(
        values.len() == expected_values_len,
        "values length {} != expected {expected_values_len} ({n_active} active edges * stride {stride})",
        values.len()
    );
    if !deep {
        return Ok(n_active);
    }
    let mut acc: u64 = 0;
    for block in 0..n_blocks {
        let start = block * 8;
        let end = (start + 8).min(active_bits.len());
        for &w in &active_bits[start..end] {
            acc += u64::from(w.count_ones());
        }
        let expected = u32::try_from(acc).context("active edge count overflows u32")?;
        ensure!(
            rank_dir[block + 1] == expected,
            "rank_dir[{}] = {} disagrees with cumulative popcount {expected}",
            block + 1,
            rank_dir[block + 1]
        );
    }
    if n_channels & 1 == 1 && stride > 0 {
        for (i, chunk) in values.chunks_exact(stride).enumerate() {
            ensure!(
                chunk[stride - 1] >> 4 == 0,
                "values[{i}] has non-zero unused high nibble for odd channel count {n_channels}"
            );
        }
    }
    Ok(n_active)
}

/// Validated metadata extracted from a `.char` sidecar before leaking its mapping.
pub struct ValidatedCharacter {
    pub char_id: [u8; 16],
    pub channels: Vec<ChannelMeta>,
    pub builtin_slots: [Option<u8>; CHAR_CHANNELS],
    pub stride: usize,
    pub n_active: usize,
}

/// Strictly validates every invariant of an `SWCHAR01` sidecar (including full
/// O(N) `rank_dir` popcount verification, odd-channel padding nibbles, and
/// `char_id` SHA-256 verification) against `graph_id` and `n_edges`.
pub fn validate_character_sections(secs: &MappedSections, side: &Path, graph_id: &[u8; 16], n_edges: usize) -> Result<ValidatedCharacter> {
    validate_character_sections_inner(secs, side, graph_id, n_edges, true)
}

/// Validates an `SWCHAR01` sidecar; always checks O(1) structural invariants
/// (`graph_id`, `char_id` length, `meta`, `channels`, alignment, exact lengths,
/// trailing `active_bits` padding bits, and `rank_dir` endpoints), and performs
/// full O(N) popcount + SHA-256 verification when `deep` is true.
pub(super) fn validate_character_sections_inner(
    secs: &MappedSections,
    side: &Path,
    graph_id: &[u8; 16],
    n_edges: usize,
    deep: bool,
) -> Result<ValidatedCharacter> {
    let id_bytes = secs.get("graph_id").with_context(|| format!("{} has no graph_id", side.display()))?;
    let file_graph_id: [u8; 16] = id_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid graph_id length ({})", side.display(), id_bytes.len()))?;
    ensure!(
        &file_graph_id == graph_id,
        "{}: character graph_id ({}) does not match graph ({}); rebuild `.char`",
        side.display(),
        sha256::hex(&file_graph_id),
        sha256::hex(graph_id)
    );

    let char_id_bytes = secs.get("char_id").with_context(|| format!("{} has no char_id", side.display()))?;
    let file_char_id: [u8; 16] = char_id_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid char_id length ({})", side.display(), char_id_bytes.len()))?;

    const MAX_CHAR_META_BYTES: usize = 4 * 1024 * 1024;
    const MAX_CHAR_CHANNELS_BYTES: usize = 64 * 1024;

    let meta_bytes = secs.get("meta").with_context(|| format!("{} has no meta", side.display()))?;
    ensure!(
        meta_bytes.len() <= MAX_CHAR_META_BYTES,
        "{}: meta section ({} bytes) exceeds {} byte limit",
        side.display(),
        meta_bytes.len(),
        MAX_CHAR_META_BYTES
    );
    let meta: serde_json::Value = serde_json::from_slice(meta_bytes).with_context(|| format!("{}: reading character meta", side.display()))?;
    ensure!(meta.is_object(), "{}: meta JSON must be an object", side.display());
    ensure!(
        meta["format"].as_u64() == Some(u64::from(CHAR_FORMAT)),
        "{}: character format {} isn't {CHAR_FORMAT}",
        side.display(),
        meta["format"]
    );
    if let Some(hex_gid) = meta["graph_id"].as_str() {
        ensure!(hex_gid == sha256::hex(graph_id), "{}: meta graph_id disagrees with graph", side.display());
    }
    if let Some(hex_cid) = meta["char_id"].as_str() {
        ensure!(
            hex_cid == sha256::hex(&file_char_id),
            "{}: meta char_id disagrees with char_id section",
            side.display()
        );
    }

    let channels_bytes = secs.get("channels").with_context(|| format!("{} has no channels", side.display()))?;
    ensure!(
        channels_bytes.len() <= MAX_CHAR_CHANNELS_BYTES,
        "{}: channels section ({} bytes) exceeds {} byte limit",
        side.display(),
        channels_bytes.len(),
        MAX_CHAR_CHANNELS_BYTES
    );
    let channels: Vec<ChannelMeta> = serde_json::from_slice(channels_bytes).with_context(|| format!("{}: reading channels", side.display()))?;
    let builtin_slots = validate_channels(&channels).with_context(|| format!("{}: invalid channels", side.display()))?;

    let active_bytes = secs.get("active_bits").with_context(|| format!("{} has no active_bits", side.display()))?;
    let active_bits: &[u64] = if active_bytes.is_empty() {
        &[]
    } else {
        bytemuck::try_cast_slice(active_bytes).map_err(|e| anyhow::anyhow!("{}: active_bits alignment/length: {e:?}", side.display()))?
    };

    let rank_bytes = secs.get("rank_dir").with_context(|| format!("{} has no rank_dir", side.display()))?;
    let rank_dir: &[u32] = if rank_bytes.is_empty() {
        &[]
    } else {
        bytemuck::try_cast_slice(rank_bytes).map_err(|e| anyhow::anyhow!("{}: rank_dir alignment/length: {e:?}", side.display()))?
    };

    let values = secs.get("values").with_context(|| format!("{} has no values", side.display()))?;
    let tod_periods = secs.get("tod_periods").unwrap_or(&[]);

    let n_active =
        validate_bitmap_and_values(active_bits, rank_dir, values, channels.len(), Some(n_edges), deep).with_context(|| format!("{}", side.display()))?;

    let expected_tod_len = n_active.checked_mul(2).context("tod_periods byte length overflows")?;
    ensure!(
        tod_periods.is_empty() || tod_periods.len() == expected_tod_len,
        "{}: tod_periods length {} != 0 or {expected_tod_len} ({n_active} active edges * 2)",
        side.display(),
        tod_periods.len()
    );

    if deep {
        let computed_char_id = compute_char_id_with_tod(channels_bytes, active_bits, values, tod_periods);
        ensure!(
            computed_char_id == file_char_id,
            "{}: char_id ({}) does not match content digest ({})",
            side.display(),
            sha256::hex(&file_char_id),
            sha256::hex(&computed_char_id)
        );
    }

    let stride = channels.len().div_ceil(2);
    Ok(ValidatedCharacter {
        char_id: file_char_id,
        channels,
        builtin_slots,
        stride,
        n_active,
    })
}

/// Writes an `SWCHAR01` sidecar at `out` stamped with an explicit `graph_id`.
pub fn save_character_for(out: &Path, graph_id: [u8; 16], payload: CharacterPayload<'_>) -> Result<u64> {
    let _ = validate_channels(payload.channels)?;
    let n_active = validate_bitmap_and_values(payload.active_bits, payload.rank_dir, payload.values, payload.channels.len(), None, true)?;
    let expected_tod_len = n_active.checked_mul(2).context("tod_periods byte length overflows")?;
    ensure!(
        payload.tod_periods.is_empty() || payload.tod_periods.len() == expected_tod_len,
        "tod_periods length {} != 0 or {expected_tod_len} ({n_active} active edges * 2)",
        payload.tod_periods.len()
    );

    let channels_bytes = serde_json::to_vec(payload.channels)?;
    let char_id = compute_char_id_with_tod(&channels_bytes, payload.active_bits, payload.values, payload.tod_periods);

    let mut meta = payload.meta.clone();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    if let Some(m) = meta.as_object_mut() {
        m.insert("format".into(), CHAR_FORMAT.into());
        m.insert("graph_id".into(), sha256::hex(&graph_id).into());
        m.insert("char_id".into(), sha256::hex(&char_id).into());
    }
    let meta_bytes = sha256::canonical_json_bytes(&meta);

    let mut secs: Vec<(&str, &[u8])> = vec![
        ("graph_id", &graph_id),
        ("char_id", &char_id),
        ("meta", &meta_bytes),
        ("channels", &channels_bytes),
        ("active_bits", bytemuck::cast_slice(payload.active_bits)),
        ("rank_dir", bytemuck::cast_slice(payload.rank_dir)),
        ("values", payload.values),
    ];
    if !payload.tod_periods.is_empty() {
        secs.push(("tod_periods", payload.tod_periods));
    }
    sections::write_atomic(out, CHAR_MAGIC, &secs)
}

/// Writes an `SWCHAR01` sidecar beside `graph` (`<graph>.char`), stamped with
/// the graph's `graph_id`.
pub fn save_character(graph: &Path, payload: CharacterPayload<'_>) -> Result<u64> {
    let graph_id = read_graph_id(graph)?;
    save_character_for(&char_path(graph), graph_id, payload)
}

/// Copies a `.char` sidecar from a v4 graph to its upgraded v5 graph,
/// validating against `src_graph_id` and re-stamping with `dst_graph_id`.
/// Valid because v4 -> v5 upgrade preserves edge numbering identically.
///
/// Writes to a unique sibling temp file, unmaps `src_char`, and atomically
/// renames into `dst_char` so same-inode replacement is safe.
pub fn restamp_character(src_char: &Path, src_graph_id: &[u8; 16], dst_char: &Path, dst_graph_id: [u8; 16], n_edges: usize) -> Result<u64> {
    let secs = MappedSections::open(src_char, CHAR_MAGIC)?;
    let validated = validate_character_sections(&secs, src_char, src_graph_id, n_edges)?;
    let (staged, bytes) = {
        let mut meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("character has no meta")?).context("reading character meta")?;
        ensure!(meta.is_object(), "character meta JSON must be an object");
        if let Some(m) = meta.as_object_mut() {
            m.insert("format".into(), CHAR_FORMAT.into());
            m.insert("graph_id".into(), sha256::hex(&dst_graph_id).into());
            m.insert("char_id".into(), sha256::hex(&validated.char_id).into());
        }
        let meta_bytes = sha256::canonical_json_bytes(&meta);
        let mut out_secs: Vec<(&str, &[u8])> = vec![
            ("graph_id", &dst_graph_id),
            ("char_id", &validated.char_id),
            ("meta", &meta_bytes),
            ("channels", secs.get("channels").context("character has no channels")?),
            ("active_bits", secs.get("active_bits").context("character has no active_bits")?),
            ("rank_dir", secs.get("rank_dir").context("character has no rank_dir")?),
            ("values", secs.get("values").context("character has no values")?),
        ];
        if let Some(tod) = secs.get("tod_periods")
            && !tod.is_empty()
        {
            out_secs.push(("tod_periods", tod));
        }
        sections::write_staged(dst_char, CHAR_MAGIC, &out_secs)?
    };
    drop(secs);
    staged.commit(dst_char)?;
    Ok(bytes)
}

impl Graph {
    /// Strictly validates (full O(N) + SHA-256) and attaches a `.char` sidecar
    /// to this graph. Failed loads never leak `Mmap`.
    pub fn try_load_character(&mut self, side: &Path) -> Result<()> {
        self.try_load_character_with_verify(side, true)
    }

    /// Validates and attaches a `.char` sidecar to this graph. When `deep` is
    /// false, checks O(1) structural invariants without faulting interior pages;
    /// when `deep` is true, also verifies cumulative popcounts, odd-channel
    /// padding nibbles, and the `char_id` SHA-256 digest.
    pub fn try_load_character_with_verify(&mut self, side: &Path, deep: bool) -> Result<()> {
        let secs = MappedSections::open(side, CHAR_MAGIC)?;
        let v = validate_character_sections_inner(&secs, side, &self.graph_id, self.n_edges(), deep)?;
        let leaked = secs.into_leaked();
        let active_bits = leaked["active_bits"];
        let rank_dir = leaked["rank_dir"];
        let tod_periods = leaked.get("tod_periods").copied().unwrap_or(&[]);
        self.character = Some(CharacterData {
            char_id: v.char_id,
            channels: Arc::from(v.channels),
            builtin_slots: v.builtin_slots,
            stride: v.stride,
            n_active: v.n_active,
            active_bits: if active_bits.is_empty() { &[] } else { bytemuck::cast_slice(active_bits) },
            rank_dir: if rank_dir.is_empty() { &[] } else { bytemuck::cast_slice(rank_dir) },
            values: leaked["values"],
            tod_periods,
            meta: leaked["meta"],
        });
        Ok(())
    }

    /// Loads `<graph>.char` beside `path` when present, logging errors without
    /// failing the graph load (matching [`Self::with_areas`]). Large graphs
    /// (> `DEEP_VERIFY_EDGE_LIMIT`) stay lazy on startup unless `force_deep` is set.
    pub(super) fn with_character(mut self, path: &Path, force_deep: bool) -> Graph {
        let side = char_path(path);
        let deep = force_deep || self.n_edges() <= DEEP_VERIFY_EDGE_LIMIT;
        if side.exists()
            && let Err(e) = self.try_load_character_with_verify(&side, deep)
        {
            eprintln!("{}: {e:#}", side.display());
        }
        self
    }

    /// Whether a validated `.char` sidecar is attached to this graph.
    #[inline]
    pub fn has_character(&self) -> bool {
        self.character.is_some()
    }

    /// Whether the attached `.char` sidecar includes per-edge time-of-day
    /// activity periods (`tod_periods`).
    #[inline]
    pub fn has_tod(&self) -> bool {
        self.character.as_ref().is_some_and(|ch| !ch.tod_periods.is_empty())
    }

    /// Canonical 32-character lowercase hex `char_id`, when a `.char` sidecar is loaded.
    pub fn char_id_hex(&self) -> Option<String> {
        self.character.as_ref().map(CharacterData::char_id_hex)
    }

    /// Resolves a channel name (built-in or custom) to its slot index in `values`.
    #[inline]
    pub fn char_channel_slot(&self, name: &str) -> Option<usize> {
        let ch = self.character.as_ref()?;
        ch.channels.iter().position(|c| c.id == name)
    }

    /// O(1) lookup from a built-in canonical channel index (`CH_*`) to its slot in `values`.
    #[inline]
    pub fn char_builtin_slot(&self, builtin: usize) -> Option<usize> {
        let ch = self.character.as_ref()?;
        ch.builtin_slots.get(builtin).and_then(|s| s.map(usize::from))
    }

    /// Sparse active-edge index (`0..n_active`) for stretch `e` via rank/select.
    #[inline]
    pub(crate) fn char_active_index(&self, e: usize) -> Option<usize> {
        let ch = self.character.as_ref()?;
        let w = e >> 6;
        let word = *ch.active_bits.get(w)?;
        let bit = 1u64 << (e & 63);
        if (word & bit) == 0 {
            return None;
        }
        let block = e >> 9;
        let mut idx = *ch.rank_dir.get(block)? as usize;
        let prefix = ch.active_bits.get((block << 3)..w)?;
        for &bits in prefix {
            idx = idx.checked_add(bits.count_ones() as usize)?;
        }
        idx = idx.checked_add((word & (bit - 1)).count_ones() as usize)?;
        Some(idx)
    }

    /// Packed 4-bit channel nibbles for an active-edge index returned by [`Self::char_active_index`].
    #[inline]
    pub(crate) fn char_scores_packed_at(&self, idx: usize) -> Option<&[u8]> {
        let ch = self.character.as_ref()?;
        let off = idx.checked_mul(ch.stride)?;
        let end = off.checked_add(ch.stride)?;
        ch.values.get(off..end)
    }

    /// Packed 4-bit channel nibbles for stretch `e` (`len == stride`), or `None`
    /// if the graph has no `.char` sidecar or `e` has no active character score.
    ///
    /// Fast path: 1 occupancy bit check exits immediately for inactive edges;
    /// active edges take 1 superblock lookup + at most 7 `popcnt` instructions.
    #[inline]
    pub fn char_scores_packed(&self, e: usize) -> Option<&[u8]> {
        let idx = self.char_active_index(e)?;
        self.char_scores_packed_at(idx)
    }

    /// Raw 4-bit time-of-day activity nibbles `[morning, day, evening, late]` (`0..=15`)
    /// for stretch `e`, or `None` when `tod_periods` is absent or `e` is inactive.
    #[inline]
    pub fn char_tod_nibbles(&self, e: usize) -> Option<[u8; 4]> {
        let idx = self.char_active_index(e)?;
        self.char_tod_nibbles_at(idx)
    }

    #[inline]
    pub(crate) fn char_tod_nibbles_at(&self, idx: usize) -> Option<[u8; 4]> {
        let ch = self.character.as_ref()?;
        if ch.tod_periods.is_empty() {
            return None;
        }
        let off = idx.checked_mul(2)?;
        let b0 = *ch.tod_periods.get(off)?;
        let b1 = *ch.tod_periods.get(off + 1)?;
        Some([b0 & 0x0f, b0 >> 4, b1 & 0x0f, b1 >> 4])
    }

    /// O(1) interpolated time-of-day activity in `[0.0, 1.0]` for active-edge
    /// index `idx` given period weights `[morning, day, evening, late]`.
    #[inline]
    pub(crate) fn char_tod_activity_at(&self, idx: usize, weights: [f32; 4]) -> f32 {
        let Some(nibs) = self.char_tod_nibbles_at(idx) else {
            return 1.0;
        };
        let sum = weights[0] * f32::from(nibs[0]) + weights[1] * f32::from(nibs[1]) + weights[2] * f32::from(nibs[2]) + weights[3] * f32::from(nibs[3]);
        (sum / 15.0).clamp(0.0, 1.0)
    }

    /// O(1) time-of-day activity in `[0.0, 1.0]` for stretch `e` given period
    /// weights `[morning, day, evening, late]`.
    ///
    /// Returns `1.0` when `!has_tod()`, `0.0` when `has_tod()` and `e` is
    /// inactive, and `clamp(sum(weights[p] * nibble_p / 15.0), 0.0, 1.0)` for
    /// active edges.
    #[inline]
    pub fn char_tod_activity(&self, e: usize, weights: [f32; 4]) -> f32 {
        if !self.has_tod() {
            return 1.0;
        }
        let Some(idx) = self.char_active_index(e) else {
            return 0.0;
        };
        self.char_tod_activity_at(idx, weights)
    }

    /// Raw 4-bit score (`0..=15`) for stretch `e` and channel `slot`.
    #[inline]
    pub fn char_raw_nibble(&self, e: usize, slot: usize) -> u8 {
        let Some(ch) = self.character.as_ref() else {
            return 0;
        };
        if slot >= ch.channels.len() {
            return 0;
        }
        let Some(packed) = self.char_scores_packed(e) else {
            return 0;
        };
        let byte = packed[slot >> 1];
        if slot & 1 == 0 { byte & 0x0f } else { byte >> 4 }
    }

    /// Normalized character score in `[0.0, 1.0]` (`nibble as f32 / 15.0`) for
    /// stretch `e` and channel `slot`.
    #[inline]
    pub fn char_score(&self, e: usize, slot: usize) -> f32 {
        self.char_raw_nibble(e, slot) as f32 / 15.0
    }

    /// Normalized character score in `[0.0, 1.0]` for stretch `e` and built-in
    /// channel `builtin` (`CH_*`).
    #[inline]
    pub fn char_builtin_score(&self, e: usize, builtin: usize) -> f32 {
        let Some(slot) = self.char_builtin_slot(builtin) else {
            return 0.0;
        };
        self.char_score(e, slot)
    }
}

/// Packs sparse per-edge channel nibbles into `(active_bits, rank_dir, values)`.
///
/// `entries` must be sorted by ascending `edge` with unique edge IDs `< n_edges`,
/// and each nibble vector must have length `n_channels` with values in `0..=15`.
pub fn pack_sparse_nibbles(n_edges: usize, n_channels: usize, entries: &[(u32, &[u8])]) -> Result<(Vec<u64>, Vec<u32>, Vec<u8>)> {
    ensure!((1..=MAX_CHAR_CHANNELS).contains(&n_channels), "channel count {n_channels} out of range");
    let stride = n_channels.div_ceil(2);
    let mut active_bits = vec![0u64; n_edges.div_ceil(64)];
    let mut values = Vec::with_capacity(entries.len().saturating_mul(stride));
    let mut prev: Option<u32> = None;
    for &(edge, nibbles) in entries {
        ensure!((edge as usize) < n_edges, "edge {edge} out of range ({n_edges})");
        ensure!(nibbles.len() == n_channels, "nibble slice len {} != {n_channels}", nibbles.len());
        if let Some(p) = prev {
            ensure!(edge > p, "entries must be strictly sorted by edge id");
        }
        prev = Some(edge);
        for &v in nibbles {
            ensure!(v <= 15, "edge {edge} nibble {v} exceeds 4-bit range (0..=15)");
        }
        if nibbles.iter().all(|&v| v == 0) {
            continue;
        }
        let e = edge as usize;
        active_bits[e >> 6] |= 1u64 << (e & 63);
        for pair in nibbles.chunks(2) {
            let lo = pair[0];
            let hi = pair.get(1).copied().unwrap_or(0);
            values.push(lo | (hi << 4));
        }
    }
    let rank_dir = build_rank_dir(&active_bits, n_edges)?;
    Ok((active_bits, rank_dir, values))
}

/// Packs 4-bit time-of-day activity nibbles `[morning, day, evening, late]`
/// (`0..=15`) aligned 1:1 with the active edges marked in `active_bits`.
///
/// `entries` must contain unique active edge IDs `< n_edges` with nibbles in
/// `0..=15`; any active edge absent from `entries` gets `[0, 0, 0, 0]`.
pub fn pack_tod_periods(n_edges: usize, active_bits: &[u64], entries: &[(u32, [u8; 4])]) -> Result<Vec<u8>> {
    let rank_dir = build_rank_dir(active_bits, n_edges)?;
    let n_active = *rank_dir.last().unwrap_or(&0) as usize;
    let mut out = vec![0u8; n_active.checked_mul(2).context("tod_periods length overflows")?];
    let mut seen = vec![false; n_active];
    for &(edge, nibs) in entries {
        ensure!((edge as usize) < n_edges, "edge {edge} out of range ({n_edges})");
        for &v in &nibs {
            ensure!(v <= 15, "edge {edge} tod nibble {v} exceeds 4-bit range (0..=15)");
        }
        let e = edge as usize;
        let w = e >> 6;
        let bit = 1u64 << (e & 63);
        ensure!(active_bits[w] & bit != 0, "tod_periods edge {edge} is not active in active_bits");
        let block = e >> 9;
        let mut idx = rank_dir[block] as usize;
        for &bits in &active_bits[(block << 3)..w] {
            idx += bits.count_ones() as usize;
        }
        idx += (active_bits[w] & (bit - 1)).count_ones() as usize;
        ensure!(!seen[idx], "duplicate tod_periods edge {edge}");
        seen[idx] = true;
        out[idx * 2] = nibs[0] | (nibs[1] << 4);
        out[idx * 2 + 1] = nibs[2] | (nibs[3] << 4);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("sw-char-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn synth_graph(n_edges: usize, graph_id: [u8; 16]) -> Graph {
        let mut g = Graph::empty();
        g.graph_id = graph_id;
        g.set_v4_edges(
            Box::leak(vec![0u32; n_edges].into_boxed_slice()),
            Box::leak(vec![0u32; n_edges].into_boxed_slice()),
            Box::leak(vec![0u32; n_edges].into_boxed_slice()),
            Box::leak(vec![10.0f32; n_edges].into_boxed_slice()),
            &[],
        );
        g
    }

    #[test]
    fn roundtrip_and_rank_dir_across_edge_boundaries() {
        let dir = tmp_dir("boundaries");
        let channels: Vec<ChannelMeta> = (0..CHAR_CHANNELS)
            .map(ChannelMeta::builtin)
            .chain(std::iter::once(ChannelMeta::named("murals")))
            .collect();
        assert_eq!(channels.len(), 7); // odd count exercises unused high-nibble zeroing

        for n_edges in [0usize, 1, 63, 64, 65, 511, 512, 513, 2000] {
            let mut expected: Vec<[u8; 7]> = vec![[0; 7]; n_edges];
            let mut entries_owned: Vec<(u32, [u8; 7])> = Vec::new();
            for (e, exp_slot) in expected.iter_mut().enumerate() {
                // Populate boundary indices plus a pseudo-random subset.
                if e == 0 || e + 1 == n_edges || e % 63 == 0 || e % 64 == 0 || e % 511 == 0 || e % 512 == 0 || (e * 37 + 11) % 13 == 0 {
                    let mut nibs = [0u8; 7];
                    for (slot, dst) in nibs.iter_mut().enumerate() {
                        *dst = (((e * 7 + slot * 3 + 1) % 15) + 1) as u8;
                    }
                    *exp_slot = nibs;
                    entries_owned.push((e as u32, nibs));
                }
            }
            let refs: Vec<(u32, &[u8])> = entries_owned.iter().map(|(e, n)| (*e, n.as_slice())).collect();
            let (active_bits, rank_dir, values) = pack_sparse_nibbles(n_edges, channels.len(), &refs).unwrap();
            assert_eq!(active_bits.len(), n_edges.div_ceil(64));
            assert_eq!(rank_dir.len(), n_edges.div_ceil(512) + 1);
            assert_eq!(*rank_dir.last().unwrap() as usize, entries_owned.len());

            let graph_id = [0x42; 16];
            let out = dir.join(format!("g_{n_edges}.swmap.char"));
            let meta = serde_json::json!({"source": "test", "nEdges": n_edges});
            let written = save_character_for(
                &out,
                graph_id,
                CharacterPayload {
                    channels: &channels,
                    active_bits: &active_bits,
                    rank_dir: &rank_dir,
                    values: &values,
                    tod_periods: &[],
                    meta: &meta,
                },
            )
            .unwrap();
            assert!(written > 0);

            let mut g = synth_graph(n_edges, graph_id);
            assert!(!g.has_character());
            assert_eq!(g.char_id_hex(), None);
            g.try_load_character(&out).unwrap();
            assert!(g.has_character());
            assert_eq!(g.char_id_hex().unwrap().len(), 32);

            for (i, name) in CHAR_CHANNEL_NAMES.iter().enumerate() {
                assert_eq!(g.char_channel_slot(name), Some(i));
                assert_eq!(g.char_builtin_slot(i), Some(i));
            }
            assert_eq!(g.char_channel_slot("murals"), Some(6));
            assert_eq!(g.char_channel_slot("unknown"), None);

            for (e, exp) in expected.iter().enumerate() {
                let any = exp.iter().any(|&v| v > 0);
                assert_eq!(g.char_scores_packed(e).is_some(), any, "n_edges={n_edges} edge={e}");
                for (slot, &exp_nib) in exp.iter().enumerate() {
                    assert_eq!(g.char_raw_nibble(e, slot), exp_nib, "n_edges={n_edges} edge={e} slot={slot}");
                    let want_score = exp_nib as f32 / 15.0;
                    assert!((g.char_score(e, slot) - want_score).abs() < 1e-7);
                    if slot < CHAR_CHANNELS {
                        assert!((g.char_builtin_score(e, slot) - want_score).abs() < 1e-7);
                    }
                }
                assert_eq!(g.char_raw_nibble(e, 7), 0);
            }
            // Out-of-bounds edges never panic and return None / 0.
            assert!(g.char_scores_packed(n_edges).is_none());
            assert!(g.char_scores_packed(n_edges + 1000).is_none());
            assert_eq!(g.char_raw_nibble(n_edges, 0), 0);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_rejects_corruption_mismatch_padding_and_truncation() {
        let dir = tmp_dir("corrupt");
        let n_edges = 70usize; // 2 words; upper 58 bits of word 1 are padding!
        let graph_id = [0x11; 16];
        let channels = vec![ChannelMeta::builtin(CH_VIBRANT), ChannelMeta::builtin(CH_WATERFRONT)];
        let (active_bits, rank_dir, values) = pack_sparse_nibbles(n_edges, 2, &[(0, &[12, 3]), (69, &[15, 0])]).unwrap();
        let channels_bytes = serde_json::to_vec(&channels).unwrap();
        let char_id = compute_char_id(&channels_bytes, &active_bits, &values);
        let meta_bytes = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&char_id),
        }))
        .unwrap();

        let write_raw = |name: &str, secs: &[(&str, &[u8])]| {
            let p = dir.join(name);
            sections::write_atomic(&p, CHAR_MAGIC, secs).unwrap();
            p
        };

        // 1. Bad graph_id
        let bad_gid = [0x22; 16];
        let p = write_raw(
            "bad_gid.char",
            &[
                ("graph_id", &bad_gid),
                ("char_id", &char_id),
                ("meta", &meta_bytes),
                ("channels", &channels_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &values),
            ],
        );
        let mut g = synth_graph(n_edges, graph_id);
        assert!(g.try_load_character(&p).is_err());

        // 2. Bad char_id (tampered values)
        let mut bad_values = values.clone();
        bad_values[0] ^= 0x01;
        let p = write_raw(
            "bad_cid.char",
            &[
                ("graph_id", &graph_id),
                ("char_id", &char_id),
                ("meta", &meta_bytes),
                ("channels", &channels_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &bad_values),
            ],
        );
        assert!(g.try_load_character(&p).is_err());

        // 3. Non-zero padding bit past n_edges (bit 70 = word 1 bit 6)
        let mut bad_bits = active_bits.clone();
        bad_bits[1] |= 1u64 << 6;
        let bad_rank = vec![0u32, 3u32];
        let pad_values = vec![values[0], values[1], 0x55];
        let pad_cid = compute_char_id(&channels_bytes, &bad_bits, &pad_values);
        let pad_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&pad_cid),
        }))
        .unwrap();
        let p = write_raw(
            "pad_bit.char",
            &[
                ("graph_id", &graph_id),
                ("char_id", &pad_cid),
                ("meta", &pad_meta),
                ("channels", &channels_bytes),
                ("active_bits", bytemuck::cast_slice(&bad_bits)),
                ("rank_dir", bytemuck::cast_slice(&bad_rank)),
                ("values", &pad_values),
            ],
        );
        assert!(g.try_load_character(&p).is_err());

        // 4. Bad rank_dir (inconsistent popcount)
        let bad_rank = vec![0u32, 1u32];
        let p = write_raw(
            "bad_rank.char",
            &[
                ("graph_id", &graph_id),
                ("char_id", &char_id),
                ("meta", &meta_bytes),
                ("channels", &channels_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&bad_rank)),
                ("values", &values),
            ],
        );
        assert!(g.try_load_character(&p).is_err());

        // 5. Truncated file
        let valid_p = write_raw(
            "valid.char",
            &[
                ("graph_id", &graph_id),
                ("char_id", &char_id),
                ("meta", &meta_bytes),
                ("channels", &channels_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &values),
            ],
        );
        let mut raw = std::fs::read(&valid_p).unwrap();
        raw.truncate(raw.len() - 5);
        let trunc_p = dir.join("trunc.char");
        std::fs::write(&trunc_p, &raw).unwrap();
        assert!(g.try_load_character(&trunc_p).is_err());

        // 6. Builtin slot mapping when only subset of builtins present (e.g. waterfront at slot 1)
        g.try_load_character(&valid_p).unwrap();
        assert_eq!(g.char_builtin_slot(CH_VIBRANT), Some(0));
        assert_eq!(g.char_builtin_slot(CH_WATERFRONT), Some(1));
        assert_eq!(g.char_builtin_slot(CH_INDIE), None);
        assert_eq!(g.char_builtin_score(0, CH_WATERFRONT), 3.0 / 15.0);
        assert_eq!(g.char_builtin_score(0, CH_INDIE), 0.0);

        // 7. Restamp to new graph_id preserves char_id and scores
        let dst_gid = [0x99; 16];
        let dst_p = dir.join("restamped.char");
        restamp_character(&valid_p, &graph_id, &dst_p, dst_gid, n_edges).unwrap();
        let mut g2 = synth_graph(n_edges, dst_gid);
        g2.try_load_character(&dst_p).unwrap();
        assert_eq!(g2.char_id_hex(), g.char_id_hex());
        assert_eq!(g2.char_raw_nibble(0, 0), 12);
        assert_eq!(g2.char_raw_nibble(0, 1), 3);
        assert_eq!(g2.char_raw_nibble(69, 0), 15);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn channel_name_and_metadata_validation() {
        assert!(validate_channel_name("vibrant").is_ok());
        assert!(validate_channel_name("murals").is_ok());
        assert!(validate_channel_name("street_art-2").is_ok());
        assert!(validate_channel_name("").is_err());
        assert!(validate_channel_name("Murals").is_err());
        assert!(validate_channel_name("123bad").is_err());
        assert!(validate_channel_name("has space").is_err());
        assert!(validate_channel_name("parks").is_err());
        assert!(validate_channel_name("lively").is_err());
        assert!(validate_channel_name("trendy").is_err());
        assert!(validate_channel_name(&"a".repeat(33)).is_err());

        // Builtin mismatch rejected
        assert!(validate_channels(&[]).is_err());
        assert!(
            validate_channels(&[ChannelMeta {
                id: "vibrant".into(),
                builtin: None
            }])
            .is_err()
        );
        assert!(
            validate_channels(&[ChannelMeta {
                id: "vibrant".into(),
                builtin: Some(2)
            }])
            .is_err()
        );
        assert!(
            validate_channels(&[ChannelMeta {
                id: "murals".into(),
                builtin: Some(0)
            }])
            .is_err()
        );
        assert!(validate_channels(&[ChannelMeta::named("murals"), ChannelMeta::named("murals")]).is_err());
        assert!(pack_sparse_nibbles(4, 1, &[(0, &[16])]).is_err(), "nibble > 15 must error");
    }

    #[test]
    fn rejects_odd_channel_nonzero_high_nibble_and_supports_same_inode_restamp() {
        let dir = tmp_dir("odd_and_inplace");
        let n_edges = 16usize;
        let graph_id = [0x33; 16];
        let channels = vec![ChannelMeta::builtin(CH_VIBRANT)]; // odd count = 1, stride = 1
        let (active_bits, rank_dir, values) = pack_sparse_nibbles(n_edges, 1, &[(2, &[9])]).unwrap();

        // Tamper upper unused nibble of byte 0 (0x19 instead of 0x09) with matching char_id.
        let bad_values = vec![0x19u8];
        let ch_bytes = serde_json::to_vec(&channels).unwrap();
        let bad_cid = compute_char_id(&ch_bytes, &active_bits, &bad_values);
        let bad_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&bad_cid),
        }))
        .unwrap();
        let bad_path = dir.join("odd_high_nibble.char");
        sections::write_atomic(
            &bad_path,
            CHAR_MAGIC,
            &[
                ("graph_id", &graph_id),
                ("char_id", &bad_cid),
                ("meta", &bad_meta),
                ("channels", &ch_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &bad_values),
            ],
        )
        .unwrap();
        let mut g = synth_graph(n_edges, graph_id);
        assert!(
            g.try_load_character(&bad_path).is_err(),
            "odd channel non-zero high nibble must fail deep validation"
        );

        // Same-inode replacement in restamp_character (`src == dst`).
        let path = dir.join("inplace.char");
        save_character_for(
            &path,
            graph_id,
            CharacterPayload {
                channels: &channels,
                active_bits: &active_bits,
                rank_dir: &rank_dir,
                values: &values,
                tod_periods: &[],
                meta: &serde_json::json!({"source": "test"}),
            },
        )
        .unwrap();
        let new_gid = [0x77; 16];
        restamp_character(&path, &graph_id, &path, new_gid, n_edges).unwrap();
        let mut g2 = synth_graph(n_edges, new_gid);
        g2.try_load_character(&path).unwrap();
        assert_eq!(g2.char_raw_nibble(2, 0), 9);

        // Lazy (!deep) validation checks O(1) bounds without hashing interior pages,
        // and char_scores_packed stays panic-free even if rank_dir was tampered under !deep.
        let mut bad_rank = vec![0u32, 999u32, 1u32]; // 2 blocks for 600 edges; block 1 tampered to 999
        let n_big = 600usize;
        let (big_bits, _, big_vals) = pack_sparse_nibbles(n_big, 1, &[(550, &[7])]).unwrap();
        let big_cid = compute_char_id(&ch_bytes, &big_bits, &big_vals);
        let big_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&new_gid),
            "char_id": sha256::hex(&big_cid),
        }))
        .unwrap();
        let lazy_path = dir.join("lazy_tampered_rank.char");
        bad_rank[1] = 999;
        sections::write_atomic(
            &lazy_path,
            CHAR_MAGIC,
            &[
                ("graph_id", &new_gid),
                ("char_id", &big_cid),
                ("meta", &big_meta),
                ("channels", &ch_bytes),
                ("active_bits", bytemuck::cast_slice(&big_bits)),
                ("rank_dir", bytemuck::cast_slice(&bad_rank)),
                ("values", &big_vals),
            ],
        )
        .unwrap();
        let mut g_big = synth_graph(n_big, new_gid);
        assert!(g_big.try_load_character(&lazy_path).is_err(), "deep check catches tampered interior rank_dir");
        // O(1) lazy load passes header checks, and lookup returns None instead of panicking!
        g_big.try_load_character_with_verify(&lazy_path, false).unwrap();
        assert_eq!(g_big.char_scores_packed(550), None);
        assert_eq!(g_big.char_raw_nibble(550, 0), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tod_periods_roundtrip_backwards_compat_validation_and_restamp() {
        let dir = tmp_dir("tod");
        let n_edges = 600usize;
        let graph_id = [0x55; 16];
        let channels = vec![ChannelMeta::builtin(CH_VIBRANT), ChannelMeta::builtin(CH_NIGHTLIFE)];
        let entries: [(u32, &[u8]); 3] = [(1, &[12, 0]), (65, &[8, 15]), (520, &[10, 10])];
        let (active_bits, rank_dir, values) = pack_sparse_nibbles(n_edges, 2, &entries).unwrap();
        let ch_bytes = serde_json::to_vec(&channels).unwrap();

        // 1. Backwards compatibility: without tod_periods, char_id equals Phase 1 compute_char_id,
        // has_tod() is false, and char_tod_activity() returns 1.0 everywhere.
        let p_no_tod = dir.join("no_tod.char");
        save_character_for(
            &p_no_tod,
            graph_id,
            CharacterPayload {
                channels: &channels,
                active_bits: &active_bits,
                rank_dir: &rank_dir,
                values: &values,
                tod_periods: &[],
                meta: &serde_json::json!({"source": "test"}),
            },
        )
        .unwrap();
        let mut g_no_tod = synth_graph(n_edges, graph_id);
        g_no_tod.try_load_character(&p_no_tod).unwrap();
        assert!(!g_no_tod.has_tod());
        assert_eq!(g_no_tod.char_tod_nibbles(1), None);
        assert_eq!(g_no_tod.char_tod_activity(1, [0.0, 0.0, 0.0, 1.0]), 1.0);
        assert_eq!(g_no_tod.char_tod_activity(0, [1.0, 0.0, 0.0, 0.0]), 1.0);
        let id_no_tod = compute_char_id(&ch_bytes, &active_bits, &values);
        assert_eq!(g_no_tod.char_id_hex().unwrap(), sha256::hex(&id_no_tod));

        // 2. With tod_periods: char_id changes, round-trips cleanly across superblocks,
        // and char_tod_activity computes exact weighted dot product clamped to [0, 1].
        let tod_periods = pack_tod_periods(n_edges, &active_bits, &[(1, [15, 12, 3, 0]), (65, [0, 3, 12, 15]), (520, [15, 15, 15, 15])]).unwrap();
        assert_eq!(tod_periods.len(), 6);
        let p_tod = dir.join("with_tod.char");
        save_character_for(
            &p_tod,
            graph_id,
            CharacterPayload {
                channels: &channels,
                active_bits: &active_bits,
                rank_dir: &rank_dir,
                values: &values,
                tod_periods: &tod_periods,
                meta: &serde_json::json!({"source": "test"}),
            },
        )
        .unwrap();
        let mut g_tod = synth_graph(n_edges, graph_id);
        g_tod.try_load_character(&p_tod).unwrap();
        assert!(g_tod.has_tod());
        assert_ne!(g_tod.char_id_hex(), g_no_tod.char_id_hex());
        assert_eq!(g_tod.char_tod_nibbles(1), Some([15, 12, 3, 0]));
        assert_eq!(g_tod.char_tod_nibbles(65), Some([0, 3, 12, 15]));
        assert_eq!(g_tod.char_tod_nibbles(520), Some([15, 15, 15, 15]));
        assert_eq!(g_tod.char_tod_nibbles(0), None);
        assert!((g_tod.char_tod_activity(1, [1.0, 0.0, 0.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!((g_tod.char_tod_activity(1, [0.0, 0.0, 0.0, 1.0]) - 0.0).abs() < 1e-6);
        assert!((g_tod.char_tod_activity(65, [0.0, 0.0, 0.5, 0.5]) - (13.5 / 15.0)).abs() < 1e-6);
        assert_eq!(g_tod.char_tod_activity(0, [1.0, 0.0, 0.0, 0.0]), 0.0);

        // 3. Restamp carries tod_periods and preserves char_id.
        let dst_gid = [0x88; 16];
        let p_restamp = dir.join("restamped_tod.char");
        restamp_character(&p_tod, &graph_id, &p_restamp, dst_gid, n_edges).unwrap();
        let mut g_re = synth_graph(n_edges, dst_gid);
        g_re.try_load_character(&p_restamp).unwrap();
        assert!(g_re.has_tod());
        assert_eq!(g_re.char_id_hex(), g_tod.char_id_hex());
        assert_eq!(g_re.char_tod_nibbles(65), Some([0, 3, 12, 15]));

        // 4. Reject mismatched tod_periods length (in save_character_for AND load).
        assert!(
            save_character_for(
                &dir.join("bad_len.char"),
                graph_id,
                CharacterPayload {
                    channels: &channels,
                    active_bits: &active_bits,
                    rank_dir: &rank_dir,
                    values: &values,
                    tod_periods: &[0x12, 0x34, 0x56],
                    meta: &serde_json::json!({}),
                },
            )
            .is_err()
        );
        let bad_tod = [0x12u8, 0x34, 0x56];
        let bad_cid = compute_char_id_with_tod(&ch_bytes, &active_bits, &values, &bad_tod);
        let bad_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&bad_cid),
        }))
        .unwrap();
        let bad_p = dir.join("bad_tod_raw.char");
        sections::write_atomic(
            &bad_p,
            CHAR_MAGIC,
            &[
                ("graph_id", &graph_id),
                ("char_id", &bad_cid),
                ("meta", &bad_meta),
                ("channels", &ch_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &values),
                ("tod_periods", &bad_tod),
            ],
        )
        .unwrap();
        let mut g_bad = synth_graph(n_edges, graph_id);
        assert!(g_bad.try_load_character(&bad_p).is_err());

        // 5. Tampering tod_periods breaks char_id verification.
        let mut tampered_tod = tod_periods.clone();
        tampered_tod[0] ^= 0x0f;
        let orig_cid = compute_char_id_with_tod(&ch_bytes, &active_bits, &values, &tod_periods);
        let orig_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&orig_cid),
        }))
        .unwrap();
        let tamp_p = dir.join("tampered_tod.char");
        sections::write_atomic(
            &tamp_p,
            CHAR_MAGIC,
            &[
                ("graph_id", &graph_id),
                ("char_id", &orig_cid),
                ("meta", &orig_meta),
                ("channels", &ch_bytes),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &values),
                ("tod_periods", &tampered_tod),
            ],
        )
        .unwrap();
        assert!(g_bad.try_load_character(&tamp_p).is_err());

        // 6. Duplicate edge IDs are rejected by `pack_tod_periods`.
        assert!(
            pack_tod_periods(n_edges, &active_bits, &[(1, [15, 10, 2, 0]), (1, [1, 2, 3, 4])]).is_err(),
            "duplicate edge ID in pack_tod_periods must be rejected"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_meta_and_channels_sections_before_json_parse() {
        let dir = std::env::temp_dir().join(format!("sw-char-oversized-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let graph_id = [0x55; 16];
        let char_id = [0x66; 16];
        let active_bits = [0u64; 1];
        let rank_dir = [0u32; 2];

        // Oversized channels section (> 64 KiB).
        let huge_channels = vec![b' '; 65 * 1024];
        let ok_meta = serde_json::to_vec(&serde_json::json!({
            "format": CHAR_FORMAT,
            "graph_id": sha256::hex(&graph_id),
            "char_id": sha256::hex(&char_id),
        }))
        .unwrap();
        let p_ch = dir.join("huge_channels.char");
        sections::write_atomic(
            &p_ch,
            CHAR_MAGIC,
            &[
                ("graph_id", &graph_id),
                ("char_id", &char_id),
                ("meta", &ok_meta),
                ("channels", &huge_channels),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &[]),
            ],
        )
        .unwrap();
        let mut g = synth_graph(8, graph_id);
        let err = g.try_load_character(&p_ch).unwrap_err().to_string();
        assert!(err.contains("channels section") && err.contains("exceeds"), "{err}");

        // Oversized meta section (> 4 MiB).
        let huge_meta = vec![b' '; 4 * 1024 * 1024 + 16];
        let p_meta = dir.join("huge_meta.char");
        sections::write_atomic(
            &p_meta,
            CHAR_MAGIC,
            &[
                ("graph_id", &graph_id),
                ("char_id", &char_id),
                ("meta", &huge_meta),
                ("channels", b"[]"),
                ("active_bits", bytemuck::cast_slice(&active_bits)),
                ("rank_dir", bytemuck::cast_slice(&rank_dir)),
                ("values", &[]),
            ],
        )
        .unwrap();
        let err = g.try_load_character(&p_meta).unwrap_err().to_string();
        assert!(err.contains("meta section") && err.contains("exceeds"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
