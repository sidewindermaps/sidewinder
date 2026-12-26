//! Streaming disk/memory spill backends, RAII temporary spill directory,
//! lock-free positional upward shard reader, rank-range output buckets, and
//! direct streaming `SWTTCH01` assembly for multifrontal Turn-Table CCH.

use super::super::super::Hierarchy;
use super::super::io::{build_meta_bytes, build_meta_bytes_v2};
use super::super::v2::{V2_BLOCK_MASK, V2_BLOCK_SIZE, V2_PAGE_ALIGN, VertexDirStats};
use super::super::{Counts, Entry, LONG_ARC, LoopEntry, MAGIC, MAGIC_V2, Profile, WIDE_PORT, pack_ports};
use super::{Customized, WriteReport};
use crate::graph::Graph;
use crate::sections::Writer;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Arc-count threshold above which [`SpillMode::Auto`] uses on-disk spill
/// shards rather than keeping upward/bucket streams in RAM.
pub(crate) const DISK_SPILL_ARC_THRESHOLD: usize = 1_000_000;

/// Number of rank-range buckets for Phase 2 -> Phase 3 streaming assembly.
const NUM_OUTPUT_BUCKETS: usize = 64;
/// Per-worker write buffer size per output bucket (`64 KiB`).
pub(crate) const WORKER_BUCKET_BUF_BYTES: usize = 64 * 1024;
/// Per-worker buffered writer size for upward spill shards (`4 MiB`).
const UPWARD_SHARD_BUF_BYTES: usize = 4 * 1024 * 1024;
/// Streaming positional write buffer per `SWTTCH01` section in Phase 3.
pub(crate) const STREAM_SECTION_BUF_BYTES: usize = 4 * 1024 * 1024;

/// Controls whether intermediate Phase-1/Phase-2 spill streams live in RAM or
/// in temporary files inside `spill_dir`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpillMode {
    Auto,
    Memory,
    #[cfg(test)]
    Disk,
}

impl SpillMode {
    #[inline]
    pub(crate) fn use_disk(self, num_arcs: usize) -> bool {
        match self {
            SpillMode::Auto => num_arcs >= DISK_SPILL_ARC_THRESHOLD,
            SpillMode::Memory => false,
            #[cfg(test)]
            SpillMode::Disk => true,
        }
    }
}

/// One locally-pruned shortcut entry together with its bottom-up witness rank.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WitEntry {
    pub(crate) a: u16,
    pub(crate) b: u16,
    pub(crate) w: f32,
    pub(crate) z: u32,
}

/// One deduplicated lower excursion `(qi, pi)` used by a `LoopEntry` at `x`,
/// carrying its bottom-up witness rank `z < x` and excursion weight `w`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LoopExcursionWit {
    pub(crate) z: u32,
    pub(crate) qi: u16,
    pub(crate) pi: u16,
    pub(crate) w: f32,
}

/// Tracks current and peak temporary spill bytes on disk across all shards and
/// output buckets.
#[derive(Default)]
pub(crate) struct SpillDiskTracker {
    current: AtomicU64,
    peak: AtomicU64,
}

impl SpillDiskTracker {
    #[inline]
    pub(crate) fn add(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now = self.current.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.peak.fetch_max(now, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn sub(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.current.fetch_sub(bytes, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed)
    }
}

static SPILL_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory holding upward shards and rank-range buckets.
/// Always removed on drop (normal return, cancellation, error, or panic).
pub(crate) struct TempSpillDir {
    path: PathBuf,
}

impl TempSpillDir {
    pub(crate) fn create_in(parent: &Path) -> Result<Self> {
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SPILL_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".sw-tt-spill-{pid}-{seq}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self { path: dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating spill directory {}", dir.display())),
            }
        }
        anyhow::bail!("could not allocate unique spill directory in {}", parent.display())
    }

    /// Creates a spill directory under `parent`, falling back to
    /// [`std::env::temp_dir`] when `parent` does not exist or is not writable
    /// (used by `--dry-run` on read-only output directories).
    pub(crate) fn create_in_or_temp(parent: &Path) -> Result<Self> {
        match Self::create_in(parent) {
            Ok(d) => Ok(d),
            Err(_) => Self::create_in(&std::env::temp_dir()),
        }
    }

    #[inline]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSpillDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ============================================================================
// Compact Lower-Loop Store (Exact SWTTCH01 Layout)
// ============================================================================

/// Worker-local buffer of strict lower-loop overrides accumulated lock-free in
/// Phase 1 before deterministic merge into [`LoopStore`].
#[derive(Default)]
pub(crate) struct LocalLoops {
    /// `(rank, start_in_entries, len)`
    pub(crate) nodes: Vec<(u32, u32, u32)>,
    pub(crate) entries: Vec<LoopEntry>,
}

impl LocalLoops {
    #[inline]
    pub(crate) fn push(&mut self, rank: u32, slice: &[LoopEntry]) {
        if slice.is_empty() {
            return;
        }
        let start = u32::try_from(self.entries.len()).expect("worker loop entries overflow u32");
        self.entries.extend_from_slice(slice);
        self.nodes.push((rank, start, slice.len() as u32));
    }
}

/// Compact read-only store of strict lower-loop overrides `T^*_x < T_x`,
/// already laid out identically to `SWTTCH01`'s `loop_*` sections.
pub(crate) struct LoopStore {
    pub(crate) loop_bits: Vec<u32>,
    pub(crate) loop_nodes: Vec<u32>,
    pub(crate) loop_first: Vec<u32>,
    pub(crate) loop_entries: Vec<LoopEntry>,
}

impl LoopStore {
    pub(crate) fn merge(n: usize, locals: Vec<LocalLoops>) -> Self {
        let total_nodes: usize = locals.iter().map(|l| l.nodes.len()).sum();
        let total_entries: usize = locals.iter().map(|l| l.entries.len()).sum();
        let mut refs: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(total_nodes);
        for (wi, loc) in locals.iter().enumerate() {
            let w = wi as u32;
            for &(rank, start, len) in &loc.nodes {
                refs.push((rank, w, start, len));
            }
        }
        refs.sort_unstable_by_key(|&(rank, _, _, _)| rank);

        let mut loop_bits = vec![0u32; n.div_ceil(32)];
        let mut loop_nodes = Vec::with_capacity(total_nodes);
        let mut loop_first = Vec::with_capacity(total_nodes + 1);
        let mut loop_entries = Vec::with_capacity(total_entries);
        loop_first.push(0u32);

        for (rank, wi, start, len) in refs {
            let r = rank as usize;
            loop_bits[r >> 5] |= 1u32 << (r & 31);
            loop_nodes.push(rank);
            let s = start as usize;
            let e = s + len as usize;
            loop_entries.extend_from_slice(&locals[wi as usize].entries[s..e]);
            loop_first.push(u32::try_from(loop_entries.len()).expect("more than 4 G loop entries"));
        }

        Self {
            loop_bits,
            loop_nodes,
            loop_first,
            loop_entries,
        }
    }

    #[inline(always)]
    pub(crate) fn has_loop(&self, x: u32) -> bool {
        let word = (x >> 5) as usize;
        self.loop_bits.get(word).is_some_and(|w| w & (1u32 << (x & 31)) != 0)
    }

    #[inline]
    pub(crate) fn loops_at(&self, x: u32) -> &[LoopEntry] {
        if !self.has_loop(x) {
            return &[];
        }
        match self.loop_nodes.binary_search(&x) {
            Ok(i) => {
                let lo = self.loop_first[i] as usize;
                let hi = self.loop_first[i + 1] as usize;
                &self.loop_entries[lo..hi]
            }
            Err(_) => &[],
        }
    }
}

// ============================================================================
// Binary Varint Helpers
// ============================================================================

#[inline(always)]
fn push_count(buf: &mut Vec<u8>, cnt: u32) {
    if cnt < 255 {
        buf.push(cnt as u8);
    } else {
        buf.push(255);
        buf.extend_from_slice(&cnt.to_le_bytes());
    }
}

#[inline(always)]
fn read_count(bytes: &[u8], cursor: &mut usize) -> u32 {
    let b = bytes[*cursor];
    *cursor += 1;
    if b < 255 {
        u32::from(b)
    } else {
        let v = u32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
        *cursor += 4;
        v
    }
}

#[inline(always)]
fn push_wit_entry(buf: &mut Vec<u8>, e: WitEntry) {
    let code = pack_ports(e.a, e.b);
    buf.push(code);
    if code == WIDE_PORT {
        buf.extend_from_slice(&e.a.to_le_bytes());
        buf.extend_from_slice(&e.b.to_le_bytes());
    }
    buf.extend_from_slice(&e.w.to_le_bytes());
    buf.extend_from_slice(&e.z.to_le_bytes());
}

#[inline(always)]
fn read_wit_entry(bytes: &[u8], cursor: &mut usize) -> WitEntry {
    let code = bytes[*cursor];
    *cursor += 1;
    let (a, b) = if code != WIDE_PORT {
        (u16::from(code >> 4), u16::from(code & 0x0F))
    } else {
        let a = u16::from_le_bytes(bytes[*cursor..*cursor + 2].try_into().unwrap());
        let b = u16::from_le_bytes(bytes[*cursor + 2..*cursor + 4].try_into().unwrap());
        *cursor += 4;
        (a, b)
    };
    let w = f32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
    let z = u32::from_le_bytes(bytes[*cursor + 4..*cursor + 8].try_into().unwrap());
    *cursor += 8;
    WitEntry { a, b, w, z }
}

// ============================================================================
// Phase 1 -> Phase 2 Upward Spill Shards
// ============================================================================

/// One entry in [`SpillIndex`] locating a spilled chunk root (`16 bytes`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpillEntry {
    pub(crate) sn: u32,
    pub(crate) byte_len: u32,
    /// High 16 bits: `shard_id`; low 48 bits: byte offset within that shard.
    pub(crate) shard_and_off: u64,
}

impl SpillEntry {
    #[inline]
    pub(crate) fn new(sn: u32, shard_id: u16, offset: u64, byte_len: u32) -> Self {
        debug_assert!(offset < (1u64 << 48), "spill shard offset exceeds 256 TiB");
        Self {
            sn,
            byte_len,
            shard_and_off: ((shard_id as u64) << 48) | offset,
        }
    }

    #[inline(always)]
    pub(crate) fn shard_id(self) -> usize {
        (self.shard_and_off >> 48) as usize
    }

    #[inline(always)]
    pub(crate) fn offset(self) -> u64 {
        self.shard_and_off & ((1u64 << 48) - 1)
    }
}

/// Per-worker upward shard writer (sequential append to file or in-memory `Vec`).
pub(crate) enum UpwardShardWriter {
    Memory {
        shard_id: u16,
        buf: Vec<u8>,
    },
    Disk {
        shard_id: u16,
        writer: BufWriter<File>,
        #[cfg(not(unix))]
        path: PathBuf,
        written: u64,
        tracker: Arc<SpillDiskTracker>,
    },
}

impl UpwardShardWriter {
    pub(crate) fn create(shard_id: u16, spill_dir: Option<&Path>, tracker: Arc<SpillDiskTracker>) -> Result<Self> {
        match spill_dir {
            None => Ok(UpwardShardWriter::Memory { shard_id, buf: Vec::new() }),
            Some(dir) => {
                let path = dir.join(format!("up-shard-{shard_id}.tmp"));
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .with_context(|| format!("creating upward spill shard {}", path.display()))?;
                // Unlink immediately on Unix while holding the open FD so even
                // SIGKILL / OOM leaves zero leaked spill files on disk.
                #[cfg(unix)]
                let _ = std::fs::remove_file(&path);
                Ok(UpwardShardWriter::Disk {
                    shard_id,
                    writer: BufWriter::with_capacity(UPWARD_SHARD_BUF_BYTES, file),
                    #[cfg(not(unix))]
                    path,
                    written: 0,
                    tracker,
                })
            }
        }
    }

    #[inline]
    pub(crate) fn shard_id(&self) -> u16 {
        match self {
            UpwardShardWriter::Memory { shard_id, .. } | UpwardShardWriter::Disk { shard_id, .. } => *shard_id,
        }
    }

    #[inline]
    pub(crate) fn position(&self) -> u64 {
        match self {
            UpwardShardWriter::Memory { buf, .. } => buf.len() as u64,
            UpwardShardWriter::Disk { written, .. } => *written,
        }
    }

    pub(crate) fn write_all(&mut self, data: &[u8]) -> Result<()> {
        match self {
            UpwardShardWriter::Memory { buf, .. } => {
                buf.extend_from_slice(data);
                Ok(())
            }
            UpwardShardWriter::Disk { writer, written, tracker, .. } => {
                writer.write_all(data)?;
                let len = data.len() as u64;
                *written += len;
                tracker.add(len);
                Ok(())
            }
        }
    }

    pub(crate) fn finish(self) -> Result<UpwardShardRead> {
        match self {
            UpwardShardWriter::Memory { buf, .. } => Ok(UpwardShardRead::Memory(buf)),
            UpwardShardWriter::Disk {
                mut writer,
                #[cfg(not(unix))]
                path,
                written,
                tracker,
                ..
            } => {
                writer.flush()?;
                let file = writer.into_inner().map_err(|e| e.into_error())?;
                Ok(UpwardShardRead::Disk {
                    file,
                    #[cfg(not(unix))]
                    path,
                    written,
                    tracker,
                })
            }
        }
    }
}

pub(crate) enum UpwardShardRead {
    Memory(Vec<u8>),
    Disk {
        file: File,
        #[cfg(not(unix))]
        path: PathBuf,
        written: u64,
        tracker: Arc<SpillDiskTracker>,
    },
}

/// Read-only Phase-2 upward spill store supporting lock-free positional `pread`.
pub(crate) struct UpwardSpillReader {
    shards: Vec<UpwardShardRead>,
    index: Vec<SpillEntry>,
}

impl UpwardSpillReader {
    pub(crate) fn new(shards: Vec<UpwardShardRead>, mut index: Vec<SpillEntry>) -> Self {
        index.sort_unstable_by_key(|e| e.sn);
        Self { shards, index }
    }

    /// Loads the complete chunk envelope + payload for `chunk_root_sn` with a
    /// single lock-free `pread` (or slice copy in Memory mode).
    pub(crate) fn load_chunk(&self, chunk_root_sn: u32) -> Result<LoadedChunk> {
        let pos = self
            .index
            .binary_search_by_key(&chunk_root_sn, |e| e.sn)
            .expect("chunk root missing from SpillIndex");
        let loc = self.index[pos];
        let byte_len = loc.byte_len as usize;
        let off = loc.offset();
        let bytes = match &self.shards[loc.shard_id()] {
            UpwardShardRead::Memory(buf) => {
                let s = off as usize;
                buf[s..s + byte_len].to_vec()
            }
            UpwardShardRead::Disk { file, .. } => {
                let mut buf = vec![0u8; byte_len];
                file.read_exact_at(&mut buf, off)?;
                buf
            }
        };
        LoadedChunk::from_bytes(bytes)
    }

    /// Closes all upward shard file handles (immediately reclaiming unlinked
    /// blocks on Unix and removing files on non-Unix) before Phase 3 begins.
    pub(crate) fn unlink_all(self) {
        for shard in self.shards {
            if let UpwardShardRead::Disk {
                file,
                #[cfg(not(unix))]
                path,
                written,
                tracker,
            } = shard
            {
                drop(file);
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
                tracker.sub(written);
            }
        }
    }
}

/// One loaded upward spill chunk (either a single big supernode or up to 512
/// leaf-subtree supernodes), decoded zero-copy on demand in Phase 2.
pub(crate) struct LoadedChunk {
    bytes: Vec<u8>,
    n_records: usize,
    payload_start: usize,
}

impl LoadedChunk {
    fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() >= 4, "truncated upward spill chunk");
        let n_records = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let payload_start = 4 + n_records * 8;
        ensure!(bytes.len() >= payload_start, "truncated upward spill chunk directory");
        Ok(Self {
            bytes,
            n_records,
            payload_start,
        })
    }

    /// Returns the raw payload slice starting at supernode `sn_id`'s record.
    pub(crate) fn supernode_record(&self, sn_id: u32) -> &[u8] {
        // Directory is sorted by `sn_id` (`[sn_id: u32, rel_off: u32]`).
        let mut lo = 0usize;
        let mut hi = self.n_records;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let pos = 4 + mid * 8;
            let mid_sn = u32::from_le_bytes(self.bytes[pos..pos + 4].try_into().unwrap());
            match mid_sn.cmp(&sn_id) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let rel_off = u32::from_le_bytes(self.bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
                    return &self.bytes[self.payload_start + rel_off..];
                }
            }
        }
        panic!("supernode {sn_id} missing from LoadedChunk ({} records)", self.n_records);
    }
}

/// Reusable decoded per-rank upward spill record used inside Top-Down Phase 2.
#[derive(Default)]
pub(crate) struct RankSpillBuf {
    pub(crate) up_off: Vec<u32>,
    pub(crate) down_off: Vec<u32>,
    pub(crate) up_entries: Vec<WitEntry>,
    pub(crate) down_entries: Vec<WitEntry>,
    pub(crate) loop_wits: Vec<LoopExcursionWit>,
}

impl RankSpillBuf {
    /// Decodes rank `s_j` (`0 <= j < width`) from supernode record `sn_bytes`.
    pub(crate) fn decode(&mut self, sn_bytes: &[u8], width: usize, j: usize, du: usize) {
        let mut cur = if width > 1 {
            let rel = u32::from_le_bytes(sn_bytes[j * 4..(j + 1) * 4].try_into().unwrap()) as usize;
            width * 4 + rel
        } else {
            0
        };

        self.up_off.clear();
        self.up_off.reserve(du + 1);
        self.up_off.push(0);
        let mut up_total = 0u32;
        for _ in 0..du {
            up_total += read_count(sn_bytes, &mut cur);
            self.up_off.push(up_total);
        }

        self.down_off.clear();
        self.down_off.reserve(du + 1);
        self.down_off.push(0);
        let mut dn_total = 0u32;
        for _ in 0..du {
            dn_total += read_count(sn_bytes, &mut cur);
            self.down_off.push(dn_total);
        }

        self.up_entries.clear();
        self.up_entries.reserve(up_total as usize);
        for _ in 0..up_total {
            self.up_entries.push(read_wit_entry(sn_bytes, &mut cur));
        }

        self.down_entries.clear();
        self.down_entries.reserve(dn_total as usize);
        for _ in 0..dn_total {
            self.down_entries.push(read_wit_entry(sn_bytes, &mut cur));
        }

        let lw_cnt = u16::from_le_bytes(sn_bytes[cur..cur + 2].try_into().unwrap()) as usize;
        cur += 2;
        self.loop_wits.clear();
        self.loop_wits.reserve(lw_cnt);
        for _ in 0..lw_cnt {
            let z = u32::from_le_bytes(sn_bytes[cur..cur + 4].try_into().unwrap());
            let qi = u16::from_le_bytes(sn_bytes[cur + 4..cur + 6].try_into().unwrap());
            let pi = u16::from_le_bytes(sn_bytes[cur + 6..cur + 8].try_into().unwrap());
            let w = f32::from_le_bytes(sn_bytes[cur + 8..cur + 12].try_into().unwrap());
            cur += 12;
            self.loop_wits.push(LoopExcursionWit { z, qi, pi, w });
        }
    }
}

/// Buffers one chunk's supernode records during Phase 1 before flushing the
/// envelope + payload contiguously to a worker's [`UpwardShardWriter`].
#[derive(Default)]
pub(crate) struct ChunkBuilder {
    records: Vec<(u32, u32)>,
    payload: Vec<u8>,
    /// Temporary buffer holding the current multi-rank supernode (`k > 1`).
    cur_sn: u32,
    cur_width: usize,
    cur_rank_offs: Vec<u32>,
    cur_sn_body: Vec<u8>,
}

impl ChunkBuilder {
    pub(crate) fn clear(&mut self) {
        self.records.clear();
        self.payload.clear();
        self.cur_rank_offs.clear();
        self.cur_sn_body.clear();
    }

    pub(crate) fn begin_supernode(&mut self, sn_id: u32, width: usize) {
        self.cur_sn = sn_id;
        self.cur_width = width;
        if width > 1 {
            self.cur_rank_offs.clear();
            self.cur_rank_offs.reserve(width);
            self.cur_sn_body.clear();
        } else {
            let rel = u32::try_from(self.payload.len()).expect("chunk payload exceeds 4 GiB");
            self.records.push((sn_id, rel));
        }
    }

    pub(crate) fn write_rank(
        &mut self,
        up_counts: &[u32],
        down_counts: &[u32],
        up_entries: &[WitEntry],
        down_entries: &[WitEntry],
        loop_wits: &[LoopExcursionWit],
    ) {
        let dst = if self.cur_width > 1 {
            let rel = u32::try_from(self.cur_sn_body.len()).expect("supernode record exceeds 4 GiB");
            self.cur_rank_offs.push(rel);
            &mut self.cur_sn_body
        } else {
            &mut self.payload
        };
        for &c in up_counts {
            push_count(dst, c);
        }
        for &c in down_counts {
            push_count(dst, c);
        }
        for &e in up_entries {
            push_wit_entry(dst, e);
        }
        for &e in down_entries {
            push_wit_entry(dst, e);
        }
        let lw_cnt = u16::try_from(loop_wits.len()).expect("more than u16::MAX loop witnesses at one junction");
        dst.extend_from_slice(&lw_cnt.to_le_bytes());
        for &lw in loop_wits {
            dst.extend_from_slice(&lw.z.to_le_bytes());
            dst.extend_from_slice(&lw.qi.to_le_bytes());
            dst.extend_from_slice(&lw.pi.to_le_bytes());
            dst.extend_from_slice(&lw.w.to_le_bytes());
        }
    }

    pub(crate) fn finish_supernode(&mut self) {
        if self.cur_width > 1 {
            debug_assert_eq!(self.cur_rank_offs.len(), self.cur_width);
            let rel = u32::try_from(self.payload.len()).expect("chunk payload exceeds 4 GiB");
            self.records.push((self.cur_sn, rel));
            for &off in &self.cur_rank_offs {
                self.payload.extend_from_slice(&off.to_le_bytes());
            }
            self.payload.extend_from_slice(&self.cur_sn_body);
            self.cur_rank_offs.clear();
            self.cur_sn_body.clear();
        }
    }

    pub(crate) fn flush_to_shard(
        &mut self,
        root_sn: u32,
        shard: &mut UpwardShardWriter,
        spill_entries: &mut Vec<SpillEntry>,
        header_scratch: &mut Vec<u8>,
    ) -> Result<()> {
        self.records.sort_unstable_by_key(|&(sn_id, _)| sn_id);
        let n_rec = u32::try_from(self.records.len()).expect("chunk record count overflow");
        header_scratch.clear();
        header_scratch.reserve(4 + self.records.len() * 8);
        header_scratch.extend_from_slice(&n_rec.to_le_bytes());
        for &(sn_id, rel_off) in &self.records {
            header_scratch.extend_from_slice(&sn_id.to_le_bytes());
            header_scratch.extend_from_slice(&rel_off.to_le_bytes());
        }
        let start_off = shard.position();
        let total_len = u32::try_from(header_scratch.len() + self.payload.len()).expect("single upward chunk exceeds 4 GiB");
        shard.write_all(header_scratch)?;
        shard.write_all(&self.payload)?;
        spill_entries.push(SpillEntry::new(root_sn, shard.shard_id(), start_off, total_len));
        self.clear();
        Ok(())
    }
}

// ============================================================================
// Phase 2 -> Phase 3 Rank-Range Output Buckets
// ============================================================================

enum BucketSink {
    Memory(Vec<u8>),
    Disk {
        file: File,
        #[cfg(not(unix))]
        path: PathBuf,
        bytes: u64,
    },
}

/// Shared rank-range output bucket sink (`B = 64` for large graphs, `1` for
/// small graphs) fed lock-amortized by workers in Phase 2 (or Phase 1 when
/// `perfect_prune == false`), then consumed sequentially in ascending rank
/// order by Phase 3.
pub(crate) struct OutputBuckets {
    n: usize,
    num_buckets: usize,
    bucket_width: usize,
    buckets: Vec<Mutex<BucketSink>>,
    pub(crate) total_up_entries: AtomicU64,
    pub(crate) total_down_entries: AtomicU64,
    pub(crate) pruned_entries: AtomicU64,
    pub(crate) pruned_dirs: AtomicU64,
    tracker: Arc<SpillDiskTracker>,
}

impl OutputBuckets {
    pub(crate) fn create(n: usize, spill_dir: Option<&Path>, tracker: Arc<SpillDiskTracker>) -> Result<Self> {
        let num_buckets = if n < 4096 { 1 } else { NUM_OUTPUT_BUCKETS };
        let bucket_width = n.div_ceil(num_buckets).max(1);
        let mut buckets = Vec::with_capacity(num_buckets);
        for b in 0..num_buckets {
            let sink = match spill_dir {
                None => BucketSink::Memory(Vec::new()),
                Some(dir) => {
                    let path = dir.join(format!("out-bucket-{b:02}.tmp"));
                    let file = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .with_context(|| format!("creating output bucket {}", path.display()))?;
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&path);
                    BucketSink::Disk {
                        file,
                        #[cfg(not(unix))]
                        path,
                        bytes: 0,
                    }
                }
            };
            buckets.push(Mutex::new(sink));
        }
        Ok(Self {
            n,
            num_buckets,
            bucket_width,
            buckets,
            total_up_entries: AtomicU64::new(0),
            total_down_entries: AtomicU64::new(0),
            pruned_entries: AtomicU64::new(0),
            pruned_dirs: AtomicU64::new(0),
            tracker,
        })
    }

    #[inline(always)]
    pub(crate) fn num_buckets(&self) -> usize {
        self.num_buckets
    }

    #[inline(always)]
    pub(crate) fn bucket_of(&self, x: u32) -> usize {
        (x as usize) / self.bucket_width
    }

    #[inline(always)]
    pub(crate) fn bucket_range(&self, b: usize) -> (usize, usize) {
        let lo = (b * self.bucket_width).min(self.n);
        let hi = ((b + 1) * self.bucket_width).min(self.n);
        (lo, hi)
    }

    fn append_bucket(&self, b: usize, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            BucketSink::Memory(buf) => buf.extend_from_slice(data),
            BucketSink::Disk { file, bytes, .. } => {
                file.write_all(data)?;
                let len = data.len() as u64;
                *bytes += len;
                self.tracker.add(len);
            }
        }
        Ok(())
    }

    /// Reads bucket `b` completely into RAM and immediately releases its
    /// underlying disk blocks.
    fn take_bucket(&self, b: usize) -> Result<Vec<u8>> {
        let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut *guard, BucketSink::Memory(Vec::new()));
        drop(guard);
        match old {
            BucketSink::Memory(buf) => Ok(buf),
            BucketSink::Disk {
                mut file,
                #[cfg(not(unix))]
                path,
                bytes,
            } => {
                let mut buf = Vec::with_capacity(bytes as usize);
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))?;
                file.read_to_end(&mut buf)?;
                drop(file);
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
                self.tracker.sub(bytes);
                Ok(buf)
            }
        }
    }
}

/// Per-worker buffered writer into [`OutputBuckets`].
pub(crate) struct BucketWriter {
    bufs: Vec<Vec<u8>>,
    up_added: u64,
    down_added: u64,
    pruned_entries: u64,
    pruned_dirs: u64,
}

impl BucketWriter {
    pub(crate) fn new(num_buckets: usize) -> Self {
        Self {
            bufs: vec![Vec::new(); num_buckets],
            up_added: 0,
            down_added: 0,
            pruned_entries: 0,
            pruned_dirs: 0,
        }
    }

    #[inline]
    pub(crate) fn add_pruned(&mut self, entries: u64, dirs: u64) {
        self.pruned_entries += entries;
        self.pruned_dirs += dirs;
    }

    /// Appends vertex `x`'s surviving upward and downward entries to its rank
    /// bucket. Completely empty vertices emit 0 bytes (reconstructed in Phase 3).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_vertex(
        &mut self,
        x: u32,
        up_counts: &[u32],
        down_counts: &[u32],
        up_entries: &[Entry],
        down_entries: &[Entry],
        shared: &OutputBuckets,
    ) -> Result<()> {
        if up_entries.is_empty() && down_entries.is_empty() {
            return Ok(());
        }
        self.up_added += up_entries.len() as u64;
        self.down_added += down_entries.len() as u64;

        let b = shared.bucket_of(x);
        let buf = &mut self.bufs[b];
        if buf.capacity() == 0 {
            buf.reserve(WORKER_BUCKET_BUF_BYTES.min(8192));
        }

        let header_pos = buf.len();
        debug_assert!(x < 0x8000_0000, "rank exceeds 31-bit tagged bucket header");
        buf.extend_from_slice(&x.to_le_bytes());

        for &c in up_counts {
            push_count(buf, c);
        }
        for &c in down_counts {
            push_count(buf, c);
        }

        let mut any_wide = false;
        for &e in up_entries {
            let code = pack_ports(e.a, e.b);
            buf.push(code);
            if code == WIDE_PORT {
                any_wide = true;
                buf.extend_from_slice(&e.a.to_le_bytes());
                buf.extend_from_slice(&e.b.to_le_bytes());
            }
            buf.extend_from_slice(&e.w.to_le_bytes());
        }
        for &e in down_entries {
            let code = pack_ports(e.a, e.b);
            buf.push(code);
            if code == WIDE_PORT {
                any_wide = true;
                buf.extend_from_slice(&e.a.to_le_bytes());
                buf.extend_from_slice(&e.b.to_le_bytes());
            }
            buf.extend_from_slice(&e.w.to_le_bytes());
        }

        if any_wide {
            let tagged = x | 0x8000_0000;
            buf[header_pos..header_pos + 4].copy_from_slice(&tagged.to_le_bytes());
        }

        if buf.len() >= WORKER_BUCKET_BUF_BYTES {
            shared.append_bucket(b, buf)?;
            buf.clear();
        }
        Ok(())
    }

    pub(crate) fn flush_all(&mut self, shared: &OutputBuckets) -> Result<()> {
        for (b, buf) in self.bufs.iter_mut().enumerate() {
            if !buf.is_empty() {
                shared.append_bucket(b, buf)?;
                buf.clear();
            }
        }
        if self.up_added > 0 {
            shared.total_up_entries.fetch_add(self.up_added, Ordering::Relaxed);
            self.up_added = 0;
        }
        if self.down_added > 0 {
            shared.total_down_entries.fetch_add(self.down_added, Ordering::Relaxed);
            self.down_added = 0;
        }
        if self.pruned_entries > 0 {
            shared.pruned_entries.fetch_add(self.pruned_entries, Ordering::Relaxed);
            self.pruned_entries = 0;
        }
        if self.pruned_dirs > 0 {
            shared.pruned_dirs.fetch_add(self.pruned_dirs, Ordering::Relaxed);
            self.pruned_dirs = 0;
        }
        Ok(())
    }
}

// ============================================================================
// Phase 3: Direct Streaming SWTTCH01 Assembly & In-Memory Packing
// ============================================================================

/// Scans one bucket blob linearly and records the byte offset of each present
/// vertex `x in lo_b..hi_b` (pointing right past `x_tagged`) into `rec_off`.
fn index_bucket_records(bytes: &[u8], h: &Hierarchy, lo_b: usize, hi_b: usize, rec_off: &mut Vec<u64>) {
    let range_len = hi_b - lo_b;
    rec_off.clear();
    rec_off.resize(range_len, u64::MAX);
    let mut cur = 0usize;
    let total_len = bytes.len();
    while cur < total_len {
        let tagged = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap());
        cur += 4;
        let has_wide = (tagged & 0x8000_0000) != 0;
        let x = (tagged & 0x7FFF_FFFF) as usize;
        debug_assert!(x >= lo_b && x < hi_b, "vertex {x} outside bucket [{lo_b}..{hi_b})");
        rec_off[x - lo_b] = cur as u64;
        let du = (h.up_first[x + 1] - h.up_first[x]) as usize;
        let mut total_entries = 0usize;
        for _ in 0..du {
            total_entries += read_count(bytes, &mut cur) as usize;
        }
        for _ in 0..du {
            total_entries += read_count(bytes, &mut cur) as usize;
        }
        if !has_wide {
            cur += total_entries * 5;
        } else {
            for _ in 0..total_entries {
                let code = bytes[cur];
                cur += if code == WIDE_PORT { 9 } else { 5 };
            }
        }
    }
}

/// Buffered positional section writer (`write_all_at`) for Phase 3 streaming.
pub(crate) struct PosBufWriter<'a> {
    file: &'a File,
    pos: u64,
    buf: Vec<u8>,
    cap: usize,
}

impl<'a> PosBufWriter<'a> {
    pub(crate) fn new(file: &'a File, base_off: u64, cap: usize) -> Self {
        Self {
            file,
            pos: base_off,
            buf: Vec::with_capacity(cap),
            cap,
        }
    }

    #[inline(always)]
    pub(crate) fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        if self.buf.len() + data.len() > self.cap {
            self.flush()?;
            if data.len() >= self.cap {
                self.file.write_all_at(data, self.pos)?;
                self.pos += data.len() as u64;
                return Ok(());
            }
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn write_u8(&mut self, v: u8) -> Result<()> {
        if self.buf.len() == self.cap {
            self.flush()?;
        }
        self.buf.push(v);
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn write_u32(&mut self, v: u32) -> Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline(always)]
    pub(crate) fn write_u64(&mut self, v: u64) -> Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline(always)]
    pub(crate) fn write_zeros(&mut self, mut count: usize) -> Result<()> {
        const ZERO_CHUNK: [u8; 256] = [0u8; 256];
        while count > 0 {
            let take = count.min(ZERO_CHUNK.len());
            self.write_bytes(&ZERO_CHUNK[..take])?;
            count -= take;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            self.file.write_all_at(&self.buf, self.pos)?;
            self.pos += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }
}

/// Streams all 64 rank-range buckets directly into an atomic staged `SWTTCH01`
/// file without materializing the full `Customized` vectors in RAM.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pack_to_swttch01_file(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    buckets: OutputBuckets,
    loops: LoopStore,
    meta: &Value,
    finalize_meta: Option<&(dyn Fn(&mut Value) + Sync)>,
    seconds_pre: [f64; 3],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let t_pack = std::time::Instant::now();
    let n = h.n_states();
    let m = h.n_arcs();
    let total_up = buckets.total_up_entries.load(Ordering::Relaxed);
    let total_dn = buckets.total_down_entries.load(Ordering::Relaxed);
    let _ = u32::try_from(total_up).context("more than 4 G upward turn-table entries")?;
    let _ = u32::try_from(total_dn).context("more than 4 G downward turn-table entries")?;

    let mut counts = Counts {
        arcs: m as u64,
        up_entries: total_up,
        down_entries: total_dn,
        loop_nodes: loops.loop_nodes.len() as u64,
        loop_entries: loops.loop_entries.len() as u64,
        pruned_dirs: buckets.pruned_dirs.load(Ordering::Relaxed),
        pruned_entries: buckets.pruned_entries.load(Ordering::Relaxed),
        ..Counts::default()
    };

    let mut sw = Writer::staged(path, MAGIC, 18)?;
    sw.write("graph_id", &g.graph_id)?;
    let off_up_nf = sw.reserve("up_node_first", ((n + 1) * 4) as u64)?;
    let off_dn_nf = sw.reserve("down_node_first", ((n + 1) * 4) as u64)?;
    let off_up_len = sw.reserve("up_arc_len", m as u64)?;
    let off_dn_len = sw.reserve("down_arc_len", m as u64)?;
    let off_up_ports = sw.reserve("up_ports", total_up)?;
    let off_up_weights = sw.reserve("up_weights", total_up * 4)?;
    let off_dn_ports = sw.reserve("down_ports", total_dn)?;
    let off_dn_weights = sw.reserve("down_weights", total_dn * 4)?;

    let buf_cap = if m >= DISK_SPILL_ARC_THRESHOLD { STREAM_SECTION_BUF_BYTES } else { 64 * 1024 };
    let mut up_long: Vec<[u32; 2]> = Vec::new();
    let mut down_long: Vec<[u32; 2]> = Vec::new();
    let mut up_wide: Vec<[u32; 2]> = Vec::new();
    let mut down_wide: Vec<[u32; 2]> = Vec::new();
    let mut up_written = 0u64;
    let mut dn_written = 0u64;
    let mut rec_off: Vec<u64> = Vec::new();

    {
        let file = sw.file();
        let mut w_up_nf = PosBufWriter::new(file, off_up_nf, buf_cap);
        let mut w_dn_nf = PosBufWriter::new(file, off_dn_nf, buf_cap);
        let mut w_up_len = PosBufWriter::new(file, off_up_len, buf_cap);
        let mut w_dn_len = PosBufWriter::new(file, off_dn_len, buf_cap);
        let mut w_up_ports = PosBufWriter::new(file, off_up_ports, buf_cap);
        let mut w_up_weights = PosBufWriter::new(file, off_up_weights, buf_cap);
        let mut w_dn_ports = PosBufWriter::new(file, off_dn_ports, buf_cap);
        let mut w_dn_weights = PosBufWriter::new(file, off_dn_weights, buf_cap);

        for b in 0..buckets.num_buckets() {
            if stop() {
                return Ok(None);
            }
            let (lo_b, hi_b) = buckets.bucket_range(b);
            let bytes = buckets.take_bucket(b)?;
            index_bucket_records(&bytes, h, lo_b, hi_b, &mut rec_off);

            for x in lo_b..hi_b {
                if ((x - lo_b) & 16_383) == 0 && stop() {
                    return Ok(None);
                }
                w_up_nf.write_u32(up_written as u32)?;
                w_dn_nf.write_u32(dn_written as u32)?;
                let arc_lo = h.up_first[x] as usize;
                let arc_hi = h.up_first[x + 1] as usize;
                let du = arc_hi - arc_lo;
                let off = rec_off[x - lo_b];
                if off == u64::MAX {
                    if du > 0 {
                        w_up_len.write_zeros(du)?;
                        w_dn_len.write_zeros(du)?;
                        counts.empty_dirs += (du * 2) as u64;
                    }
                    continue;
                }
                let mut cur = off as usize;
                let mut u_sum = 0usize;
                for i in 0..du {
                    let c = read_count(&bytes, &mut cur);
                    u_sum += c as usize;
                    match c {
                        0 => {
                            counts.empty_dirs += 1;
                            w_up_len.write_u8(0)?;
                        }
                        1 => {
                            counts.single_dirs += 1;
                            w_up_len.write_u8(1)?;
                        }
                        k if k < u32::from(LONG_ARC) => {
                            counts.multi_dirs += 1;
                            w_up_len.write_u8(k as u8)?;
                        }
                        k => {
                            counts.multi_dirs += 1;
                            counts.long_arcs += 1;
                            w_up_len.write_u8(LONG_ARC)?;
                            up_long.push([u32::try_from(arc_lo + i).expect("arc idx u32 overflow"), k]);
                        }
                    }
                }
                let mut d_sum = 0usize;
                for i in 0..du {
                    let c = read_count(&bytes, &mut cur);
                    d_sum += c as usize;
                    match c {
                        0 => {
                            counts.empty_dirs += 1;
                            w_dn_len.write_u8(0)?;
                        }
                        1 => {
                            counts.single_dirs += 1;
                            w_dn_len.write_u8(1)?;
                        }
                        k if k < u32::from(LONG_ARC) => {
                            counts.multi_dirs += 1;
                            w_dn_len.write_u8(k as u8)?;
                        }
                        k => {
                            counts.multi_dirs += 1;
                            counts.long_arcs += 1;
                            w_dn_len.write_u8(LONG_ARC)?;
                            down_long.push([u32::try_from(arc_lo + i).expect("arc idx u32 overflow"), k]);
                        }
                    }
                }
                for _ in 0..u_sum {
                    let code = bytes[cur];
                    cur += 1;
                    if code == WIDE_PORT {
                        let a = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap());
                        let b = u16::from_le_bytes(bytes[cur + 2..cur + 4].try_into().unwrap());
                        cur += 4;
                        counts.wide_ports += 1;
                        up_wide.push([up_written as u32, (u32::from(a) << 16) | u32::from(b)]);
                    }
                    w_up_ports.write_u8(code)?;
                    w_up_weights.write_bytes(&bytes[cur..cur + 4])?;
                    cur += 4;
                    up_written += 1;
                }
                for _ in 0..d_sum {
                    let code = bytes[cur];
                    cur += 1;
                    if code == WIDE_PORT {
                        let a = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap());
                        let b = u16::from_le_bytes(bytes[cur + 2..cur + 4].try_into().unwrap());
                        cur += 4;
                        counts.wide_ports += 1;
                        down_wide.push([dn_written as u32, (u32::from(a) << 16) | u32::from(b)]);
                    }
                    w_dn_ports.write_u8(code)?;
                    w_dn_weights.write_bytes(&bytes[cur..cur + 4])?;
                    cur += 4;
                    dn_written += 1;
                }
            }
        }

        w_up_nf.write_u32(up_written as u32)?;
        w_dn_nf.write_u32(dn_written as u32)?;
        w_up_nf.flush()?;
        w_dn_nf.flush()?;
        w_up_len.flush()?;
        w_dn_len.flush()?;
        w_up_ports.flush()?;
        w_up_weights.flush()?;
        w_dn_ports.flush()?;
        w_dn_weights.flush()?;
    }

    ensure!(
        up_written == total_up && dn_written == total_dn,
        "streamed entry count mismatch (up {up_written}/{total_up}, down {dn_written}/{total_dn})"
    );

    sw.write("up_long", bytemuck::cast_slice(&up_long))?;
    sw.write("down_long", bytemuck::cast_slice(&down_long))?;
    sw.write("up_wide", bytemuck::cast_slice(&up_wide))?;
    sw.write("down_wide", bytemuck::cast_slice(&down_wide))?;
    sw.write("loop_bits", bytemuck::cast_slice(&loops.loop_bits))?;
    sw.write("loop_nodes", bytemuck::cast_slice(&loops.loop_nodes))?;
    sw.write("loop_first", bytemuck::cast_slice(&loops.loop_first))?;
    sw.write("loop_entries", bytemuck::cast_slice(&loops.loop_entries))?;

    let mut meta_owned = meta.clone();
    let pack_s_so_far = t_pack.elapsed().as_secs_f64();
    if meta_owned.get("seconds").is_none() {
        meta_owned["seconds"] = serde_json::json!({
            "weights": seconds_pre[0],
            "bottom_up": seconds_pre[1],
            "perfect": seconds_pre[2],
            "pack": pack_s_so_far,
        });
    }
    if let Some(f) = finalize_meta {
        f(&mut meta_owned);
    }
    let meta_bytes = build_meta_bytes(&meta_owned, g, hierarchy_id, profile, n, m, counts)?;
    sw.write("meta", &meta_bytes)?;

    let file_bytes = sw.commit()?;
    let pack_s = t_pack.elapsed().as_secs_f64();
    let peak_spill_bytes = buckets.tracker.peak();

    Ok(Some(WriteReport {
        file_bytes,
        counts,
        seconds: [seconds_pre[0], seconds_pre[1], seconds_pre[2], pack_s],
        peak_spill_bytes,
        format: 1,
        hot_count: 0,
        hot_raw_bytes: 0,
        hot_bytes: 0,
    }))
}

/// Streams all rank-range buckets into an in-memory [`Customized`] struct
/// (used by the existing in-memory `customize*` APIs).
pub(crate) fn pack_to_customized(
    h: &Hierarchy,
    buckets: OutputBuckets,
    loops: LoopStore,
    seconds_pre: [f64; 3],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Customized>> {
    let t_pack = std::time::Instant::now();
    let n = h.n_states();
    let m = h.n_arcs();
    let total_up = usize::try_from(buckets.total_up_entries.load(Ordering::Relaxed)).context("up entries overflow usize")?;
    let total_dn = usize::try_from(buckets.total_down_entries.load(Ordering::Relaxed)).context("down entries overflow usize")?;
    let _ = u32::try_from(total_up).context("more than 4 G upward turn-table entries")?;
    let _ = u32::try_from(total_dn).context("more than 4 G downward turn-table entries")?;

    let mut counts = Counts {
        arcs: m as u64,
        up_entries: total_up as u64,
        down_entries: total_dn as u64,
        loop_nodes: loops.loop_nodes.len() as u64,
        loop_entries: loops.loop_entries.len() as u64,
        pruned_dirs: buckets.pruned_dirs.load(Ordering::Relaxed),
        pruned_entries: buckets.pruned_entries.load(Ordering::Relaxed),
        ..Counts::default()
    };

    let mut up_node_first = Vec::with_capacity(n + 1);
    let mut down_node_first = Vec::with_capacity(n + 1);
    let mut up_arc_len = Vec::with_capacity(m);
    let mut down_arc_len = Vec::with_capacity(m);
    let mut up_ports = Vec::with_capacity(total_up);
    let mut up_weights = Vec::with_capacity(total_up);
    let mut down_ports = Vec::with_capacity(total_dn);
    let mut down_weights = Vec::with_capacity(total_dn);
    let mut up_long = Vec::new();
    let mut down_long = Vec::new();
    let mut up_wide = Vec::new();
    let mut down_wide = Vec::new();
    let mut rec_off = Vec::new();

    for b in 0..buckets.num_buckets() {
        if stop() {
            return Ok(None);
        }
        let (lo_b, hi_b) = buckets.bucket_range(b);
        let bytes = buckets.take_bucket(b)?;
        index_bucket_records(&bytes, h, lo_b, hi_b, &mut rec_off);

        for x in lo_b..hi_b {
            if ((x - lo_b) & 16_383) == 0 && stop() {
                return Ok(None);
            }
            up_node_first.push(up_weights.len() as u32);
            down_node_first.push(down_weights.len() as u32);
            let arc_lo = h.up_first[x] as usize;
            let arc_hi = h.up_first[x + 1] as usize;
            let du = arc_hi - arc_lo;
            let off = rec_off[x - lo_b];
            if off == u64::MAX {
                if du > 0 {
                    up_arc_len.resize(up_arc_len.len() + du, 0);
                    down_arc_len.resize(down_arc_len.len() + du, 0);
                    counts.empty_dirs += (du * 2) as u64;
                }
                continue;
            }
            let mut cur = off as usize;
            let mut u_sum = 0usize;
            for i in 0..du {
                let c = read_count(&bytes, &mut cur);
                u_sum += c as usize;
                match c {
                    0 => {
                        counts.empty_dirs += 1;
                        up_arc_len.push(0);
                    }
                    1 => {
                        counts.single_dirs += 1;
                        up_arc_len.push(1);
                    }
                    k if k < u32::from(LONG_ARC) => {
                        counts.multi_dirs += 1;
                        up_arc_len.push(k as u8);
                    }
                    k => {
                        counts.multi_dirs += 1;
                        counts.long_arcs += 1;
                        up_arc_len.push(LONG_ARC);
                        up_long.push([u32::try_from(arc_lo + i).expect("arc idx u32 overflow"), k]);
                    }
                }
            }
            let mut d_sum = 0usize;
            for i in 0..du {
                let c = read_count(&bytes, &mut cur);
                d_sum += c as usize;
                match c {
                    0 => {
                        counts.empty_dirs += 1;
                        down_arc_len.push(0);
                    }
                    1 => {
                        counts.single_dirs += 1;
                        down_arc_len.push(1);
                    }
                    k if k < u32::from(LONG_ARC) => {
                        counts.multi_dirs += 1;
                        down_arc_len.push(k as u8);
                    }
                    k => {
                        counts.multi_dirs += 1;
                        counts.long_arcs += 1;
                        down_arc_len.push(LONG_ARC);
                        down_long.push([u32::try_from(arc_lo + i).expect("arc idx u32 overflow"), k]);
                    }
                }
            }
            for _ in 0..u_sum {
                let code = bytes[cur];
                cur += 1;
                if code == WIDE_PORT {
                    let a = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap());
                    let b = u16::from_le_bytes(bytes[cur + 2..cur + 4].try_into().unwrap());
                    cur += 4;
                    counts.wide_ports += 1;
                    up_wide.push([up_weights.len() as u32, (u32::from(a) << 16) | u32::from(b)]);
                }
                let w = f32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap());
                cur += 4;
                up_ports.push(code);
                up_weights.push(w);
            }
            for _ in 0..d_sum {
                let code = bytes[cur];
                cur += 1;
                if code == WIDE_PORT {
                    let a = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap());
                    let b = u16::from_le_bytes(bytes[cur + 2..cur + 4].try_into().unwrap());
                    cur += 4;
                    counts.wide_ports += 1;
                    down_wide.push([down_weights.len() as u32, (u32::from(a) << 16) | u32::from(b)]);
                }
                let w = f32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap());
                cur += 4;
                down_ports.push(code);
                down_weights.push(w);
            }
        }
    }
    up_node_first.push(up_weights.len() as u32);
    down_node_first.push(down_weights.len() as u32);

    let pack_s = t_pack.elapsed().as_secs_f64();
    Ok(Some(Customized {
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
        loop_bits: loops.loop_bits,
        loop_nodes: loops.loop_nodes,
        loop_first: loops.loop_first,
        loop_entries: loops.loop_entries,
        counts,
        seconds: [seconds_pre[0], seconds_pre[1], seconds_pre[2], pack_s],
    }))
}

/// Consumes all rank-range buckets solely to compute exact [`Counts`] without
/// allocating `Customized` or writing a `.tt` file (for `--dry-run`).
pub(crate) fn pack_to_discard(
    h: &Hierarchy,
    buckets: OutputBuckets,
    loops: LoopStore,
    seconds_pre: [f64; 3],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let t_pack = std::time::Instant::now();
    let m = h.n_arcs();
    let total_up = buckets.total_up_entries.load(Ordering::Relaxed);
    let total_dn = buckets.total_down_entries.load(Ordering::Relaxed);
    let mut counts = Counts {
        arcs: m as u64,
        up_entries: total_up,
        down_entries: total_dn,
        loop_nodes: loops.loop_nodes.len() as u64,
        loop_entries: loops.loop_entries.len() as u64,
        pruned_dirs: buckets.pruned_dirs.load(Ordering::Relaxed),
        pruned_entries: buckets.pruned_entries.load(Ordering::Relaxed),
        ..Counts::default()
    };
    let mut rec_off = Vec::new();
    for b in 0..buckets.num_buckets() {
        if stop() {
            return Ok(None);
        }
        let (lo_b, hi_b) = buckets.bucket_range(b);
        let bytes = buckets.take_bucket(b)?;
        index_bucket_records(&bytes, h, lo_b, hi_b, &mut rec_off);
        for x in lo_b..hi_b {
            if ((x - lo_b) & 16_383) == 0 && stop() {
                return Ok(None);
            }
            let du = (h.up_first[x + 1] - h.up_first[x]) as usize;
            let off = rec_off[x - lo_b];
            if off == u64::MAX {
                counts.empty_dirs += (du * 2) as u64;
                continue;
            }
            let mut cur = off as usize;
            let mut sum = 0usize;
            for _ in 0..du * 2 {
                let c = read_count(&bytes, &mut cur);
                sum += c as usize;
                match c {
                    0 => counts.empty_dirs += 1,
                    1 => counts.single_dirs += 1,
                    k if k < u32::from(LONG_ARC) => counts.multi_dirs += 1,
                    _ => {
                        counts.multi_dirs += 1;
                        counts.long_arcs += 1;
                    }
                }
            }
            for _ in 0..sum {
                let code = bytes[cur];
                if code == WIDE_PORT {
                    counts.wide_ports += 1;
                    cur += 9;
                } else {
                    cur += 5;
                }
            }
        }
    }
    let pack_s = t_pack.elapsed().as_secs_f64();
    let peak_spill_bytes = buckets.tracker.peak();
    Ok(Some(WriteReport {
        file_bytes: 0,
        counts,
        seconds: [seconds_pre[0], seconds_pre[1], seconds_pre[2], pack_s],
        peak_spill_bytes,
        format: 1,
        hot_count: 0,
        hot_raw_bytes: 0,
        hot_bytes: 0,
    }))
}

// ============================================================================
// Phase 2 -> Phase 3 `SWTTCH02` Pos-Range Output Buckets & Streaming Assembly
// ============================================================================

/// Shared `pos`-range output buckets for `SWTTCH02` streaming assembly.
///
/// Separates the hot prefix (`[0, hot_count)`) and cold tail (`[hot_count, n)`)
/// into byte-balanced buckets (splitting `[0, hot_count)` and `[hot_count, n)`
/// by per-vertex estimated record bytes rather than uniform record counts so
/// high-degree top separators are spread across buckets at `<= ~250 MiB` each
/// even at Europe scale).
pub(crate) struct OutputBucketsV2 {
    /// Strictly increasing bucket boundaries (`len = num_buckets + 1`), with
    /// `bounds[0] == 0`, `bounds[hot_buckets] == hot_count`, `bounds[last] == n`.
    bounds: Vec<usize>,
    buckets: Vec<Mutex<BucketSink>>,
    pub(crate) hot_raw_bytes: AtomicU64,
    pub(crate) cold_raw_bytes: AtomicU64,
    pub(crate) empty_dirs: AtomicU64,
    pub(crate) single_dirs: AtomicU64,
    pub(crate) multi_dirs: AtomicU64,
    pub(crate) total_up_entries: AtomicU64,
    pub(crate) total_down_entries: AtomicU64,
    pub(crate) pruned_entries: AtomicU64,
    pub(crate) pruned_dirs: AtomicU64,
    pub(crate) wide_ports: AtomicU64,
    pub(crate) long_arcs: AtomicU64,
    pub(crate) loop_nodes: AtomicU64,
    pub(crate) loop_entries: AtomicU64,
    tracker: Arc<SpillDiskTracker>,
}

/// Target per-bucket byte weight for Phase 3 V2 assembly (200 MiB).
const V2_TARGET_BUCKET_BYTES: u64 = 200 * 1024 * 1024;
/// Maximum hot and cold Phase 3 output buckets (`<= 128` open files total,
/// safely below default macOS 256-FD limits while keeping Europe buckets
/// `<= ~250 MiB`).
const V2_MAX_HOT_BUCKETS: usize = 32;
const V2_MAX_COLD_BUCKETS: usize = 96;

/// Splits a contiguous `pos` subrange `[base, base + weights.len())` into
/// byte-balanced non-empty bucket boundaries (appending each bucket's upper
/// bound to `out`).
fn append_weight_balanced_bounds(weights: &[u32], base: usize, max_buckets: usize, target_bytes: u64, out: &mut Vec<usize>) {
    let len = weights.len();
    if len == 0 {
        return;
    }
    let total: u64 = weights.iter().map(|&w| u64::from(w)).sum();
    let k = (total.div_ceil(target_bytes.max(1)) as usize).clamp(1, max_buckets.max(1)).min(len);
    if k == 1 {
        out.push(base + len);
        return;
    }
    let mut acc = 0u64;
    let mut emitted = 0usize;
    let mut prev_cut = 0usize;
    for (i, &w) in weights.iter().enumerate() {
        acc += u64::from(w);
        let remaining_items = len - (i + 1);
        let remaining_buckets = k - 1 - emitted;
        // Cut as soon as cumulative weight reaches the next target share, while
        // guaranteeing every remaining bucket gets at least 1 record.
        let threshold = (u128::from(total) * (emitted as u128 + 1)) / (k as u128);
        if emitted + 1 < k && (i + 1) > prev_cut && (u128::from(acc) >= threshold || remaining_items == remaining_buckets) {
            out.push(base + i + 1);
            prev_cut = i + 1;
            emitted += 1;
            if emitted + 1 == k {
                break;
            }
        }
    }
    out.push(base + len);
}

/// Computes strictly increasing byte-balanced `pos` bucket boundaries for the
/// hot prefix `[0, hot_count)` and cold tail `[hot_count, n)`.
pub(crate) fn compute_v2_bucket_bounds(est_bytes: &[u32], hot_count: usize, max_hot: usize, max_cold: usize, target_bytes: u64) -> Vec<usize> {
    let n = est_bytes.len();
    debug_assert!(hot_count <= n);
    let mut bounds = Vec::with_capacity(max_hot + max_cold + 1);
    bounds.push(0);
    append_weight_balanced_bounds(&est_bytes[..hot_count], 0, max_hot, target_bytes, &mut bounds);
    append_weight_balanced_bounds(&est_bytes[hot_count..], hot_count, max_cold, target_bytes, &mut bounds);
    debug_assert_eq!(bounds.last().copied(), Some(n));
    bounds
}

impl OutputBucketsV2 {
    pub(crate) fn create(
        g: &Graph,
        h: &Hierarchy,
        junction: &[u32],
        rank_to_pos: &[u32],
        hot_count: usize,
        spill_dir: Option<&Path>,
        tracker: Arc<SpillDiskTracker>,
    ) -> Result<Self> {
        let n = h.n_states();
        debug_assert!(hot_count <= n);
        debug_assert_eq!(rank_to_pos.len(), n);
        let bounds = if n < 4096 {
            let mut b = Vec::with_capacity(3);
            b.push(0);
            if hot_count > 0 {
                b.push(hot_count);
            }
            if hot_count < n {
                b.push(n);
            }
            b
        } else {
            let mut est_bytes = vec![0u32; n];
            for x in 0..n {
                let pos = rank_to_pos[x] as usize;
                let du = u64::from(h.up_first[x + 1] - h.up_first[x]);
                let est = if pos < hot_count {
                    let deg = g.out_arcs(junction[x]).len() as u64;
                    64u64
                        .saturating_add(du.saturating_mul(24))
                        .saturating_add(deg.saturating_mul(deg).saturating_mul(4))
                } else {
                    32u64.saturating_add(du.saturating_mul(16))
                };
                est_bytes[pos] = est.min(u64::from(u32::MAX)) as u32;
            }
            compute_v2_bucket_bounds(&est_bytes, hot_count, V2_MAX_HOT_BUCKETS, V2_MAX_COLD_BUCKETS, V2_TARGET_BUCKET_BYTES)
        };
        let total_buckets = bounds.len().saturating_sub(1);
        let mut buckets = Vec::with_capacity(total_buckets);
        for b in 0..total_buckets {
            let sink = match spill_dir {
                None => BucketSink::Memory(Vec::new()),
                Some(dir) => {
                    let path = dir.join(format!("out-v2-bucket-{b:02}.tmp"));
                    let file = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .with_context(|| format!("creating V2 output bucket {}", path.display()))?;
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&path);
                    BucketSink::Disk {
                        file,
                        #[cfg(not(unix))]
                        path,
                        bytes: 0,
                    }
                }
            };
            buckets.push(Mutex::new(sink));
        }
        Ok(Self {
            bounds,
            buckets,
            hot_raw_bytes: AtomicU64::new(0),
            cold_raw_bytes: AtomicU64::new(0),
            empty_dirs: AtomicU64::new(0),
            single_dirs: AtomicU64::new(0),
            multi_dirs: AtomicU64::new(0),
            total_up_entries: AtomicU64::new(0),
            total_down_entries: AtomicU64::new(0),
            pruned_entries: AtomicU64::new(0),
            pruned_dirs: AtomicU64::new(0),
            wide_ports: AtomicU64::new(0),
            long_arcs: AtomicU64::new(0),
            loop_nodes: AtomicU64::new(0),
            loop_entries: AtomicU64::new(0),
            tracker,
        })
    }

    #[inline(always)]
    pub(crate) fn num_buckets(&self) -> usize {
        self.buckets.len()
    }

    #[inline(always)]
    pub(crate) fn bucket_of(&self, pos: u32) -> usize {
        self.bounds.partition_point(|&b| b <= pos as usize) - 1
    }

    #[inline(always)]
    pub(crate) fn bucket_range(&self, b: usize) -> (usize, usize) {
        (self.bounds[b], self.bounds[b + 1])
    }

    fn append_bucket(&self, b: usize, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            BucketSink::Memory(buf) => buf.extend_from_slice(data),
            BucketSink::Disk { file, bytes, .. } => {
                file.write_all(data)?;
                let len = data.len() as u64;
                *bytes += len;
                self.tracker.add(len);
            }
        }
        Ok(())
    }

    fn take_bucket(&self, b: usize) -> Result<Vec<u8>> {
        let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut *guard, BucketSink::Memory(Vec::new()));
        drop(guard);
        match old {
            BucketSink::Memory(buf) => Ok(buf),
            BucketSink::Disk {
                mut file,
                #[cfg(not(unix))]
                path,
                bytes,
            } => {
                let mut buf = Vec::with_capacity(bytes as usize);
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))?;
                file.read_to_end(&mut buf)?;
                drop(file);
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
                self.tracker.sub(bytes);
                Ok(buf)
            }
        }
    }

    fn drop_all_buckets(&self) {
        for b in 0..self.buckets.len() {
            let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
            let old = std::mem::replace(&mut *guard, BucketSink::Memory(Vec::new()));
            drop(guard);
            if let BucketSink::Disk {
                file,
                #[cfg(not(unix))]
                path,
                bytes,
            } = old
            {
                drop(file);
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
                self.tracker.sub(bytes);
            }
        }
    }

    fn counts(&self, m: usize) -> Counts {
        Counts {
            arcs: m as u64,
            empty_dirs: self.empty_dirs.load(Ordering::Relaxed),
            single_dirs: self.single_dirs.load(Ordering::Relaxed),
            multi_dirs: self.multi_dirs.load(Ordering::Relaxed),
            up_entries: self.total_up_entries.load(Ordering::Relaxed),
            down_entries: self.total_down_entries.load(Ordering::Relaxed),
            loop_nodes: self.loop_nodes.load(Ordering::Relaxed),
            loop_entries: self.loop_entries.load(Ordering::Relaxed),
            pruned_dirs: self.pruned_dirs.load(Ordering::Relaxed),
            pruned_entries: self.pruned_entries.load(Ordering::Relaxed),
            wide_ports: self.wide_ports.load(Ordering::Relaxed),
            long_arcs: self.long_arcs.load(Ordering::Relaxed),
            up_segments: 0,
            down_segments: 0,
            loop_segments: 0,
        }
    }
}

/// Per-worker buffered writer into [`OutputBucketsV2`].
pub(crate) struct BucketWriterV2 {
    bufs: Vec<Vec<u8>>,
    hot_raw_bytes: u64,
    cold_raw_bytes: u64,
    empty_dirs: u64,
    single_dirs: u64,
    multi_dirs: u64,
    up_added: u64,
    down_added: u64,
    pruned_entries: u64,
    pruned_dirs: u64,
    wide_ports: u64,
    long_arcs: u64,
    loop_nodes: u64,
    loop_entries: u64,
}

impl BucketWriterV2 {
    pub(crate) fn new(num_buckets: usize) -> Self {
        Self {
            bufs: vec![Vec::new(); num_buckets],
            hot_raw_bytes: 0,
            cold_raw_bytes: 0,
            empty_dirs: 0,
            single_dirs: 0,
            multi_dirs: 0,
            up_added: 0,
            down_added: 0,
            pruned_entries: 0,
            pruned_dirs: 0,
            wide_ports: 0,
            long_arcs: 0,
            loop_nodes: 0,
            loop_entries: 0,
        }
    }

    #[inline]
    pub(crate) fn add_pruned(&mut self, entries: u64, dirs: u64) {
        self.pruned_entries += entries;
        self.pruned_dirs += dirs;
    }

    pub(crate) fn write_record(&mut self, pos: u32, is_hot: bool, rec_bytes: &[u8], dir_stats: VertexDirStats, shared: &OutputBucketsV2) -> Result<()> {
        let rec_len = u32::try_from(rec_bytes.len()).context("single SWTTCH02 record exceeds 4 GiB")?;
        if is_hot {
            debug_assert_eq!(rec_bytes.len() % 4, 0, "hot record must be 4-byte padded");
            self.hot_raw_bytes += u64::from(rec_len);
        } else {
            self.cold_raw_bytes += u64::from(rec_len);
        }
        self.empty_dirs += dir_stats.empty_dirs;
        self.single_dirs += dir_stats.single_dirs;
        self.multi_dirs += dir_stats.multi_dirs;
        self.up_added += dir_stats.up_entries;
        self.down_added += dir_stats.down_entries;
        self.wide_ports += dir_stats.wide_ports;
        self.long_arcs += dir_stats.long_arcs;
        self.loop_nodes += dir_stats.loop_nodes;
        self.loop_entries += dir_stats.loop_entries;

        let b = shared.bucket_of(pos);
        let buf = &mut self.bufs[b];
        if buf.capacity() == 0 {
            buf.reserve(WORKER_BUCKET_BUF_BYTES.min(8192));
        }
        buf.extend_from_slice(&pos.to_le_bytes());
        buf.extend_from_slice(&rec_len.to_le_bytes());
        buf.extend_from_slice(rec_bytes);

        if buf.len() >= WORKER_BUCKET_BUF_BYTES {
            shared.append_bucket(b, buf)?;
            buf.clear();
        }
        Ok(())
    }

    pub(crate) fn flush_all(&mut self, shared: &OutputBucketsV2) -> Result<()> {
        for (b, buf) in self.bufs.iter_mut().enumerate() {
            if !buf.is_empty() {
                shared.append_bucket(b, buf)?;
                buf.clear();
            }
        }
        if self.hot_raw_bytes > 0 {
            shared.hot_raw_bytes.fetch_add(self.hot_raw_bytes, Ordering::Relaxed);
            self.hot_raw_bytes = 0;
        }
        if self.cold_raw_bytes > 0 {
            shared.cold_raw_bytes.fetch_add(self.cold_raw_bytes, Ordering::Relaxed);
            self.cold_raw_bytes = 0;
        }
        if self.empty_dirs > 0 {
            shared.empty_dirs.fetch_add(self.empty_dirs, Ordering::Relaxed);
            self.empty_dirs = 0;
        }
        if self.single_dirs > 0 {
            shared.single_dirs.fetch_add(self.single_dirs, Ordering::Relaxed);
            self.single_dirs = 0;
        }
        if self.multi_dirs > 0 {
            shared.multi_dirs.fetch_add(self.multi_dirs, Ordering::Relaxed);
            self.multi_dirs = 0;
        }
        if self.up_added > 0 {
            shared.total_up_entries.fetch_add(self.up_added, Ordering::Relaxed);
            self.up_added = 0;
        }
        if self.down_added > 0 {
            shared.total_down_entries.fetch_add(self.down_added, Ordering::Relaxed);
            self.down_added = 0;
        }
        if self.pruned_entries > 0 {
            shared.pruned_entries.fetch_add(self.pruned_entries, Ordering::Relaxed);
            self.pruned_entries = 0;
        }
        if self.pruned_dirs > 0 {
            shared.pruned_dirs.fetch_add(self.pruned_dirs, Ordering::Relaxed);
            self.pruned_dirs = 0;
        }
        if self.wide_ports > 0 {
            shared.wide_ports.fetch_add(self.wide_ports, Ordering::Relaxed);
            self.wide_ports = 0;
        }
        if self.long_arcs > 0 {
            shared.long_arcs.fetch_add(self.long_arcs, Ordering::Relaxed);
            self.long_arcs = 0;
        }
        if self.loop_nodes > 0 {
            shared.loop_nodes.fetch_add(self.loop_nodes, Ordering::Relaxed);
            self.loop_nodes = 0;
        }
        if self.loop_entries > 0 {
            shared.loop_entries.fetch_add(self.loop_entries, Ordering::Relaxed);
            self.loop_entries = 0;
        }
        Ok(())
    }
}

/// Scans one V2 bucket blob linearly and records `(byte_offset, byte_len)` for
/// every `pos in p_lo..p_hi` into `entries`.
fn index_v2_bucket_records(bytes: &[u8], p_lo: usize, p_hi: usize, entries: &mut Vec<(u64, u32)>) -> Result<()> {
    let range_len = p_hi - p_lo;
    entries.clear();
    entries.resize(range_len, (u64::MAX, 0));
    let mut cur = 0usize;
    let total = bytes.len();
    while cur < total {
        ensure!(cur + 8 <= total, "truncated V2 bucket record header");
        let pos = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(bytes[cur + 4..cur + 8].try_into().unwrap());
        cur += 8;
        ensure!(pos >= p_lo && pos < p_hi, "V2 record pos {pos} outside bucket [{p_lo}..{p_hi})");
        let end = cur.checked_add(len as usize).context("V2 bucket record length overflow")?;
        ensure!(end <= total, "truncated V2 bucket record payload at pos {pos}");
        ensure!(entries[pos - p_lo].0 == u64::MAX, "duplicate V2 record emitted for pos {pos}");
        entries[pos - p_lo] = (cur as u64, len);
        cur = end;
    }
    Ok(())
}

/// Streams all `pos`-range V2 buckets in a single pass directly into an atomic
/// staged `SWTTCH02` file with a 4 KiB-aligned `records` section.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pack_to_swttch02_file(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    hot_min: u32,
    hot_count: usize,
    hot_ranks: Vec<u32>,
    hot_rank_pos: Vec<u32>,
    buckets: OutputBucketsV2,
    meta: &Value,
    finalize_meta: Option<&(dyn Fn(&mut Value) + Sync)>,
    seconds_pre: [f64; 3],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let t_pack = std::time::Instant::now();
    let n = h.n_states();
    let m = h.n_arcs();
    let hot_raw_bytes = buckets.hot_raw_bytes.load(Ordering::Relaxed);
    let cold_raw_bytes = buckets.cold_raw_bytes.load(Ordering::Relaxed);
    let hot_bytes = hot_raw_bytes.next_multiple_of(V2_PAGE_ALIGN as u64);
    let records_len = hot_bytes.checked_add(cold_raw_bytes).context("SWTTCH02 records size overflow")?;
    let counts = buckets.counts(m);

    let mut sw = Writer::staged(path, MAGIC_V2, 7)?;
    sw.write("graph_id", &g.graph_id)?;
    sw.write("hot_ranks", bytemuck::cast_slice(&hot_ranks))?;
    sw.write("hot_rank_pos", bytemuck::cast_slice(&hot_rank_pos))?;
    drop(hot_ranks);
    drop(hot_rank_pos);

    let n_blocks = n.div_ceil(V2_BLOCK_SIZE);
    let off_block_off = sw.reserve("block_off", ((n_blocks + 1) * 8) as u64)?;
    let off_rec_rel = sw.reserve("rec_rel", (n * 4) as u64)?;
    let off_records = sw.reserve_aligned("records", records_len, V2_PAGE_ALIGN as u64)?;

    let buf_cap = if m >= DISK_SPILL_ARC_THRESHOLD { STREAM_SECTION_BUF_BYTES } else { 64 * 1024 };
    let mut entries: Vec<(u64, u32)> = Vec::new();

    {
        let file = sw.file();
        let mut w_block_off = PosBufWriter::new(file, off_block_off, buf_cap);
        let mut w_rec_rel = PosBufWriter::new(file, off_rec_rel, buf_cap);
        let mut w_records = PosBufWriter::new(file, off_records, buf_cap);

        let mut cur_off = 0u64;
        let mut block_base = 0u64;
        let mut padded_hot = hot_count == 0;

        for b in 0..buckets.num_buckets() {
            if stop() {
                buckets.drop_all_buckets();
                return Ok(None);
            }
            let (p_lo, p_hi) = buckets.bucket_range(b);
            let bytes = buckets.take_bucket(b)?;
            index_v2_bucket_records(&bytes, p_lo, p_hi, &mut entries)?;

            for pos in p_lo..p_hi {
                if ((pos - p_lo) & 16_383) == 0 && stop() {
                    buckets.drop_all_buckets();
                    return Ok(None);
                }
                if pos == hot_count && !padded_hot {
                    ensure!(
                        cur_off == hot_raw_bytes,
                        "SWTTCH02 hot byte mismatch before cold tail ({cur_off} != {hot_raw_bytes})"
                    );
                    if hot_bytes > cur_off {
                        w_records.write_zeros((hot_bytes - cur_off) as usize)?;
                        cur_off = hot_bytes;
                    }
                    padded_hot = true;
                }
                if (pos & V2_BLOCK_MASK) == 0 {
                    w_block_off.write_u64(cur_off)?;
                    block_base = cur_off;
                }
                let rel = u32::try_from(cur_off - block_base).context("SWTTCH02 64-record block exceeds 4 GiB")?;
                w_rec_rel.write_u32(rel)?;

                let (off, len) = entries[pos - p_lo];
                ensure!(off != u64::MAX, "missing SWTTCH02 record at pos {pos}");
                let s = off as usize;
                let e = s + len as usize;
                w_records.write_bytes(&bytes[s..e])?;
                cur_off += u64::from(len);
            }
        }

        // If every junction was hot (`hot_count == n > 0`), append trailing 4 KiB
        // hot-prefix padding before writing the `block_off` sentinel.
        if !padded_hot {
            ensure!(
                cur_off == hot_raw_bytes,
                "SWTTCH02 hot byte mismatch at end of records ({cur_off} != {hot_raw_bytes})"
            );
            if hot_bytes > cur_off {
                w_records.write_zeros((hot_bytes - cur_off) as usize)?;
                cur_off = hot_bytes;
            }
        }

        ensure!(cur_off == records_len, "SWTTCH02 total records byte mismatch ({cur_off} != {records_len})");
        w_block_off.write_u64(cur_off)?;
        w_block_off.flush()?;
        w_rec_rel.flush()?;
        w_records.flush()?;
    }

    let mut meta_owned = meta.clone();
    let pack_s_so_far = t_pack.elapsed().as_secs_f64();
    if meta_owned.get("seconds").is_none() {
        meta_owned["seconds"] = serde_json::json!({
            "weights": seconds_pre[0],
            "bottom_up": seconds_pre[1],
            "perfect": seconds_pre[2],
            "pack": pack_s_so_far,
        });
    }
    if let Some(f) = finalize_meta {
        f(&mut meta_owned);
    }
    let meta_bytes = build_meta_bytes_v2(
        &meta_owned,
        g,
        hierarchy_id,
        profile,
        n,
        m,
        counts,
        hot_min,
        hot_count,
        hot_raw_bytes,
        hot_bytes,
    )?;
    sw.write("meta", &meta_bytes)?;

    let file_bytes = sw.commit()?;
    let pack_s = t_pack.elapsed().as_secs_f64();
    let peak_spill_bytes = buckets.tracker.peak();

    Ok(Some(WriteReport {
        file_bytes,
        counts,
        seconds: [seconds_pre[0], seconds_pre[1], seconds_pre[2], pack_s],
        peak_spill_bytes,
        format: 2,
        hot_count: hot_count as u64,
        hot_raw_bytes,
        hot_bytes,
    }))
}

/// Discards all `SWTTCH02` buckets cleanly and returns exact [`WriteReport`]
/// stats for `--dry-run`.
pub(crate) fn pack_v2_to_discard(
    h: &Hierarchy,
    hot_count: usize,
    buckets: OutputBucketsV2,
    seconds_pre: [f64; 3],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Option<WriteReport>> {
    let t_pack = std::time::Instant::now();
    if stop() {
        buckets.drop_all_buckets();
        return Ok(None);
    }
    let counts = buckets.counts(h.n_arcs());
    let hot_raw_bytes = buckets.hot_raw_bytes.load(Ordering::Relaxed);
    let hot_bytes = hot_raw_bytes.next_multiple_of(V2_PAGE_ALIGN as u64);
    let peak_spill_bytes = buckets.tracker.peak();
    buckets.drop_all_buckets();
    let pack_s = t_pack.elapsed().as_secs_f64();
    Ok(Some(WriteReport {
        file_bytes: 0,
        counts,
        seconds: [seconds_pre[0], seconds_pre[1], seconds_pre[2], pack_s],
        peak_spill_bytes,
        format: 2,
        hot_count: hot_count as u64,
        hot_raw_bytes,
        hot_bytes,
    }))
}

#[cfg(test)]
mod v2_bucket_tests {
    use super::*;

    #[test]
    fn byte_balanced_v2_buckets_spread_heavy_top_separators() {
        // Simulate heavily front-loaded top separators: first 100 hot nodes are 50x heavier
        // than the remaining 900 hot nodes, plus 2000 cold nodes.
        let hot_count = 1000usize;
        let cold_count = 2000usize;
        let mut est = Vec::with_capacity(hot_count + cold_count);
        for i in 0..hot_count {
            est.push(if i < 100 { 50_000u32 } else { 1_000u32 });
        }
        est.extend(std::iter::repeat_n(500u32, cold_count));
        let bounds = compute_v2_bucket_bounds(&est, hot_count, 32, 96, 1_000_000);
        assert_eq!(bounds[0], 0);
        assert_eq!(*bounds.last().unwrap(), hot_count + cold_count);
        assert!(bounds.contains(&hot_count), "hot/cold boundary must be exact: {bounds:?}");
        for w in bounds.windows(2) {
            assert!(w[0] < w[1], "bucket bounds must be strictly increasing: {bounds:?}");
        }
        let hot_split_idx = bounds.iter().position(|&b| b == hot_count).unwrap();
        assert!(hot_split_idx >= 4, "expected >= 4 hot buckets, got {hot_split_idx}");
        let b0_count = bounds[1] - bounds[0];
        let b_last_hot_count = bounds[hot_split_idx] - bounds[hot_split_idx - 1];
        assert!(
            b0_count < b_last_hot_count / 5,
            "heavy top-separator bucket 0 ({b0_count} recs) must hold far fewer records than lighter last hot bucket ({b_last_hot_count} recs)"
        );
        // Every hot bucket's byte weight must stay within 1.5x of target (~1 MB).
        for b in 0..hot_split_idx {
            let sum: u64 = est[bounds[b]..bounds[b + 1]].iter().map(|&x| u64::from(x)).sum();
            assert!(sum <= 1_500_000, "hot bucket {b} weight {sum} exceeded 1.5x target");
        }
    }

    #[test]
    fn compute_v2_bucket_bounds_edge_cases() {
        // n == 0, hot_count == 0
        assert_eq!(compute_v2_bucket_bounds(&[], 0, 32, 96, 1_000_000), vec![0]);

        // hot_count == 0 (all cold, single bucket and multi-bucket)
        let cold_small = vec![100u32; 5];
        assert_eq!(compute_v2_bucket_bounds(&cold_small, 0, 32, 96, 1_000_000), vec![0, 5]);
        let cold_multi = vec![400_000u32; 10];
        let b_cold = compute_v2_bucket_bounds(&cold_multi, 0, 32, 96, 1_000_000);
        assert_eq!(b_cold.first().copied(), Some(0));
        assert_eq!(b_cold.last().copied(), Some(10));
        assert!(b_cold.len() >= 4, "expected multiple cold buckets: {b_cold:?}");
        for w in b_cold.windows(2) {
            assert!(w[0] < w[1]);
        }

        // hot_count == n (all hot, single bucket and multi-bucket)
        let hot_small = vec![100u32; 5];
        assert_eq!(compute_v2_bucket_bounds(&hot_small, 5, 32, 96, 1_000_000), vec![0, 5]);
        let hot_multi = vec![400_000u32; 10];
        let b_hot = compute_v2_bucket_bounds(&hot_multi, 10, 32, 96, 1_000_000);
        assert_eq!(b_hot.first().copied(), Some(0));
        assert_eq!(b_hot.last().copied(), Some(10));
        assert!(b_hot.len() >= 4, "expected multiple hot buckets: {b_hot:?}");
        for w in b_hot.windows(2) {
            assert!(w[0] < w[1]);
        }
    }
}
