//! Phase-1 -> Phase-2 chunked compact `f32` upward spill, flat CSR `ParamLoopStore`,
//! and Phase-2 -> Phase-3 byte-balanced `OutputBucketsV3` streaming directly into
//! an atomic staged `SWTTCH03` sidecar file.

use super::super::super::Hierarchy;
use super::super::customize::WriteReport;
use super::super::customize::front::WIT_DIRECT;
use super::super::customize::spill::{
    DISK_SPILL_ARC_THRESHOLD, PosBufWriter, STREAM_SECTION_BUF_BYTES, SpillDiskTracker, WORKER_BUCKET_BUF_BYTES, compute_v2_bucket_bounds,
};
use super::super::io::build_meta_bytes_v3;
use super::super::v2::{V2_BLOCK_MASK, V2_BLOCK_SIZE, V2_PAGE_ALIGN};
use super::super::{Counts, Profile};
use super::envelope::WitSegF32;
use super::format::{PORT_MULTI_BIT, PORT_VALUE_MASK, PORT_WIDE_ESCAPE, SegF32, VertexV3DirStats, pack_v3_port};
use super::{MAGIC_V3, ParametricSpec};
use crate::graph::Graph;
use crate::sections::Writer;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Per-worker buffered writer size for Phase-1 upward spill shards (`4 MiB`).
const PARAM_SHARD_BUF_BYTES: usize = 4 * 1024 * 1024;
/// Target per-bucket byte weight for Phase-3 V3 assembly (`200 MiB`).
const V3_TARGET_BUCKET_BYTES: u64 = 200 * 1024 * 1024;
/// Maximum hot and cold Phase-3 output buckets (`<= 128` open FDs total).
const V3_MAX_HOT_BUCKETS: usize = 32;
const V3_MAX_COLD_BUCKETS: usize = 96;

/// Sign bit used to compactly tag `WIT_DIRECT` (8 B/seg) and `u16` delta `z` (10 B/seg)
/// inside non-negative `f32` `(w0, l)` Phase-1 spill segments.
const SPILL_SIGN_BIT: u32 = 0x8000_0000;

/// Flat CSR entry header referencing a contiguous slice in a parallel segment buffer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FlatEntryMeta {
    pub(crate) a: u16,
    pub(crate) b: u16,
    pub(crate) seg_start: u32,
    pub(crate) seg_len: u16,
}

// ============================================================================
// Compact Flat CSR `ParamLoopStore` & Loop Excursion Witnesses
// ============================================================================

/// One deduplicated lower excursion `(qi, pi)` used by a parametric `T^*_x` override,
/// carrying its bottom-up witness rank `z < x` and `(w0, l)` cost.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ParamLoopExcursionWit {
    pub(crate) z: u32,
    pub(crate) qi: u16,
    pub(crate) pi: u16,
    pub(crate) w0: f32,
    pub(crate) l: f32,
}

/// Worker-local flat buffer of strict lower-loop overrides accumulated lock-free in Phase 1.
#[derive(Default)]
pub(crate) struct LocalParamLoops {
    /// `(rank, first_entry_idx, n_entries, first_seg_idx)`
    nodes: Vec<(u32, u32, u32, u32)>,
    /// Packed `(p as u32) | ((q as u32) << 16)`
    entry_pq: Vec<u32>,
    /// Per-entry segment count inside `segs` (segments are stored sequentially;
    /// `u16` avoids 2B struct padding + 4B offset per entry).
    entry_seg_len: Vec<u16>,
    /// Flat strict loop override segments (`f32`).
    segs: Vec<SegF32>,
}

impl LocalParamLoops {
    pub(crate) fn push_rank(&mut self, rank: u32, overrides: &[(u16, u16, u32, u16)], seg_buf: &[SegF32]) -> Result<()> {
        if overrides.is_empty() {
            return Ok(());
        }
        let first_e = u32::try_from(self.entry_pq.len()).context("local loop entries overflow u32")?;
        let first_s = u32::try_from(self.segs.len()).context("local loop segs overflow u32")?;
        let n_e = u32::try_from(overrides.len()).context("local rank loop count overflow u32")?;
        for &(p, q, s_start, s_len) in overrides {
            let lo = s_start as usize;
            let hi = lo + usize::from(s_len);
            self.segs.extend_from_slice(&seg_buf[lo..hi]);
            let _ = u32::try_from(self.segs.len()).context("local loop segs overflow u32")?;
            self.entry_pq.push(u32::from(p) | (u32::from(q) << 16));
            self.entry_seg_len.push(s_len);
        }
        let _ = u32::try_from(self.entry_pq.len()).context("local loop entries overflow u32")?;
        self.nodes.push((rank, first_e, n_e, first_s));
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct LoopNodeLoc {
    first_entry: u32,
    first_seg: u32,
    n_entries: u32,
    shard_id: u32,
}

struct ParamLoopShard {
    entry_pq: Vec<u32>,
    entry_seg_len: Vec<u16>,
    segs: Vec<SegF32>,
}

/// Compact sharded flat store of strict parametric lower-loop overrides
/// (~162 MB on North America, ~2.7-3.2 GB on Europe).
#[derive(Default)]
pub(crate) struct ParamLoopStore {
    loop_bits: Vec<u32>,
    loop_nodes: Vec<u32>,
    loop_locs: Vec<LoopNodeLoc>,
    shards: Vec<ParamLoopShard>,
}

impl ParamLoopStore {
    #[inline]
    pub(crate) fn n_loop_nodes(&self) -> usize {
        self.loop_nodes.len()
    }
}

/// Sequential iterator over one rank's strict parametric lower-loop entries `(p, q, segs)`.
pub(crate) struct ParamLoopIter<'a> {
    entry_pq: &'a [u32],
    entry_seg_len: &'a [u16],
    segs: &'a [SegF32],
    idx: usize,
    seg_cur: usize,
}

impl<'a> Iterator for ParamLoopIter<'a> {
    type Item = (u16, u16, &'a [SegF32]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.idx >= self.entry_pq.len() {
            return None;
        }
        let v = self.entry_pq[self.idx];
        let slen = usize::from(self.entry_seg_len[self.idx]);
        self.idx += 1;
        let s0 = self.seg_cur;
        let s1 = s0 + slen;
        self.seg_cur = s1;
        Some(((v & 0xFFFF) as u16, (v >> 16) as u16, &self.segs[s0..s1]))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.entry_pq.len() - self.idx;
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for ParamLoopIter<'_> {}

impl ParamLoopStore {
    pub(crate) fn merge(n: usize, locals: Vec<LocalParamLoops>) -> Result<Self> {
        let total_nodes: usize = locals.iter().map(|l| l.nodes.len()).sum();

        let mut shards: Vec<ParamLoopShard> = Vec::with_capacity(locals.len());
        let mut refs: Vec<(u32, LoopNodeLoc)> = Vec::with_capacity(total_nodes);
        for mut loc in locals {
            if loc.nodes.is_empty() {
                continue;
            }
            let shard_id = u32::try_from(shards.len()).context("loop shard count overflow u32")?;
            for (rank, first_entry, n_entries, first_seg) in std::mem::take(&mut loc.nodes) {
                refs.push((
                    rank,
                    LoopNodeLoc {
                        first_entry,
                        first_seg,
                        n_entries,
                        shard_id,
                    },
                ));
            }
            if loc.entry_pq.capacity() > loc.entry_pq.len() + (loc.entry_pq.len() >> 3) {
                loc.entry_pq.shrink_to_fit();
            }
            if loc.entry_seg_len.capacity() > loc.entry_seg_len.len() + (loc.entry_seg_len.len() >> 3) {
                loc.entry_seg_len.shrink_to_fit();
            }
            if loc.segs.capacity() > loc.segs.len() + (loc.segs.len() >> 3) {
                loc.segs.shrink_to_fit();
            }
            shards.push(ParamLoopShard {
                entry_pq: loc.entry_pq,
                entry_seg_len: loc.entry_seg_len,
                segs: loc.segs,
            });
        }

        refs.sort_unstable_by_key(|&(rank, _)| rank);

        let mut loop_bits = vec![0u32; n.div_ceil(32)];
        let mut loop_nodes = Vec::with_capacity(refs.len());
        let mut loop_locs = Vec::with_capacity(refs.len());
        for (rank, loc) in refs {
            let r = rank as usize;
            loop_bits[r >> 5] |= 1u32 << (r & 31);
            loop_nodes.push(rank);
            loop_locs.push(loc);
        }

        Ok(Self {
            loop_bits,
            loop_nodes,
            loop_locs,
            shards,
        })
    }

    #[inline(always)]
    pub(crate) fn has_loop(&self, rank: u32) -> bool {
        let word = (rank >> 5) as usize;
        self.loop_bits.get(word).is_some_and(|w| w & (1u32 << (rank & 31)) != 0)
    }

    #[inline]
    pub(crate) fn entries(&self, rank: u32) -> ParamLoopIter<'_> {
        if !self.has_loop(rank) {
            return ParamLoopIter {
                entry_pq: &[],
                entry_seg_len: &[],
                segs: &[],
                idx: 0,
                seg_cur: 0,
            };
        }
        match self.loop_nodes.binary_search(&rank) {
            Ok(i) => {
                let loc = self.loop_locs[i];
                let shard = &self.shards[loc.shard_id as usize];
                let e0 = loc.first_entry as usize;
                let e1 = e0 + loc.n_entries as usize;
                ParamLoopIter {
                    entry_pq: &shard.entry_pq[e0..e1],
                    entry_seg_len: &shard.entry_seg_len[e0..e1],
                    segs: &shard.segs,
                    idx: 0,
                    seg_cur: loc.first_seg as usize,
                }
            }
            Err(_) => ParamLoopIter {
                entry_pq: &[],
                entry_seg_len: &[],
                segs: &[],
                idx: 0,
                seg_cur: 0,
            },
        }
    }
}

// ============================================================================
// Phase-1 -> Phase-2 Compact `f32` Upward Spill Store & Flat CSR Decoder
// ============================================================================

#[inline(always)]
fn push_var_u32(buf: &mut Vec<u8>, v: u32) {
    if v < 255 {
        buf.push(v as u8);
    } else {
        buf.push(255);
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

#[inline(always)]
fn read_var_u32(bytes: &[u8], cur: &mut usize) -> u32 {
    let b = bytes[*cur];
    *cur += 1;
    if b < 255 {
        u32::from(b)
    } else {
        let v = u32::from_le_bytes(bytes[*cur..*cur + 4].try_into().unwrap());
        *cur += 4;
        v
    }
}

#[inline(always)]
fn push_spill_port_and_nsegs(buf: &mut Vec<u8>, a: u16, b: u16, n_segs: u16) {
    debug_assert!(n_segs >= 1);
    let is_multi = n_segs > 1;
    let code = pack_v3_port(a, b, is_multi);
    buf.push(code);
    if (code & PORT_VALUE_MASK) == PORT_WIDE_ESCAPE {
        buf.extend_from_slice(&a.to_le_bytes());
        buf.extend_from_slice(&b.to_le_bytes());
    }
    if is_multi {
        if n_segs < 255 {
            buf.push(n_segs as u8);
        } else {
            buf.push(255);
            buf.extend_from_slice(&n_segs.to_le_bytes());
        }
    }
}

#[inline(always)]
fn read_spill_port_and_nsegs(bytes: &[u8], cur: &mut usize) -> (u16, u16, u16) {
    let code = bytes[*cur];
    *cur += 1;
    let is_multi = (code & PORT_MULTI_BIT) != 0;
    let val = code & PORT_VALUE_MASK;
    let (a, b) = if val != PORT_WIDE_ESCAPE {
        (u16::from(val >> 3), u16::from(val & 0x07))
    } else {
        let a = u16::from_le_bytes(bytes[*cur..*cur + 2].try_into().unwrap());
        let b = u16::from_le_bytes(bytes[*cur + 2..*cur + 4].try_into().unwrap());
        *cur += 4;
        (a, b)
    };
    let n_segs = if !is_multi {
        1
    } else {
        let nb = bytes[*cur];
        *cur += 1;
        if nb < 255 {
            u16::from(nb)
        } else {
            let v = u16::from_le_bytes(bytes[*cur..*cur + 2].try_into().unwrap());
            *cur += 2;
            v
        }
    };
    (a, b, n_segs)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChunkLoc {
    pub(crate) chunk_root: u32,
    pub(crate) shard_id: u16,
    pub(crate) len: u32,
    pub(crate) offset: u64,
}

enum ShardSink {
    Memory(Vec<u8>),
    Disk {
        writer: BufWriter<File>,
        #[cfg(not(unix))]
        path: PathBuf,
        written: u64,
        tracker: Arc<SpillDiskTracker>,
    },
}

pub(crate) struct ParamShardWriter {
    shard_id: u16,
    sink: ShardSink,
    index: Vec<ChunkLoc>,
}

impl ParamShardWriter {
    pub(crate) fn create(shard_id: u16, spill_dir: Option<&Path>, tracker: Arc<SpillDiskTracker>) -> Result<Self> {
        let sink = match spill_dir {
            Some(dir) => {
                let path = dir.join(format!("param-up-shard-{shard_id}.tmp"));
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .with_context(|| format!("creating parametric upward spill shard {}", path.display()))?;
                #[cfg(unix)]
                let _ = std::fs::remove_file(&path);
                ShardSink::Disk {
                    writer: BufWriter::with_capacity(PARAM_SHARD_BUF_BYTES, file),
                    #[cfg(not(unix))]
                    path,
                    written: 0,
                    tracker,
                }
            }
            None => ShardSink::Memory(Vec::new()),
        };
        Ok(Self {
            shard_id,
            sink,
            index: Vec::new(),
        })
    }

    pub(crate) fn write_chunk(&mut self, chunk_root: u32, payload: &[u8]) -> Result<()> {
        let len = u32::try_from(payload.len()).context("param spill chunk exceeds 4 GiB")?;
        let offset = match &mut self.sink {
            ShardSink::Memory(buf) => {
                let off = buf.len() as u64;
                buf.extend_from_slice(payload);
                off
            }
            ShardSink::Disk { writer, written, tracker, .. } => {
                let off = *written;
                writer.write_all(payload)?;
                let n = u64::from(len);
                *written += n;
                tracker.add(n);
                off
            }
        };
        self.index.push(ChunkLoc {
            chunk_root,
            shard_id: self.shard_id,
            len,
            offset,
        });
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<(ShardRead, Vec<ChunkLoc>)> {
        let read = match self.sink {
            ShardSink::Memory(buf) => ShardRead::Memory(buf),
            ShardSink::Disk {
                mut writer,
                #[cfg(not(unix))]
                path,
                written,
                tracker,
            } => {
                writer.flush()?;
                let file = writer.into_inner().map_err(|e| e.into_error())?;
                ShardRead::Disk {
                    file,
                    #[cfg(not(unix))]
                    path,
                    written,
                    tracker,
                }
            }
        };
        Ok((read, self.index))
    }
}

/// Accumulates `<= 512` supernode records into one compact chunk before flushing to `ParamShardWriter`.
#[derive(Default)]
pub(crate) struct ParamChunkBuilder {
    payload: Vec<u8>,
    dir: Vec<(u32, u32, u32)>,
    cur_sn: u32,
    cur_start: usize,
    rank_offs: Vec<u32>,
}

impl ParamChunkBuilder {
    pub(crate) fn clear(&mut self) {
        self.payload.clear();
        self.dir.clear();
        self.rank_offs.clear();
    }

    #[inline]
    pub(crate) fn payload_capacity(&self) -> usize {
        self.payload.capacity()
    }

    pub(crate) fn begin_supernode(&mut self, sn_id: u32, k: usize) {
        self.cur_sn = sn_id;
        self.cur_start = self.payload.len();
        self.rank_offs.clear();
        self.rank_offs.reserve(k);
    }

    pub(crate) fn begin_rank(&mut self) {
        self.rank_offs.push((self.payload.len() - self.cur_start) as u32);
    }

    pub(crate) fn push_arc_flat(&mut self, pivot_rank: u32, entries: &[FlatEntryMeta], segs: &[WitSegF32]) {
        push_var_u32(&mut self.payload, entries.len() as u32);
        for e in entries {
            push_spill_port_and_nsegs(&mut self.payload, e.a, e.b, e.seg_len);
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            for s in &segs[lo..hi] {
                let w0_bits = s.w0.to_bits();
                let l_bits = s.l.to_bits();
                debug_assert_eq!(w0_bits & SPILL_SIGN_BIT, 0, "negative w0 in spill");
                debug_assert_eq!(l_bits & SPILL_SIGN_BIT, 0, "negative l in spill");
                if s.z == WIT_DIRECT && (l_bits & SPILL_SIGN_BIT) == 0 {
                    self.payload.extend_from_slice(&w0_bits.to_le_bytes());
                    self.payload.extend_from_slice(&(l_bits | SPILL_SIGN_BIT).to_le_bytes());
                } else if s.z < pivot_rank && (pivot_rank - s.z) <= u32::from(u16::MAX) && (w0_bits & SPILL_SIGN_BIT) == 0 && (l_bits & SPILL_SIGN_BIT) == 0 {
                    let delta = (pivot_rank - s.z) as u16;
                    self.payload.extend_from_slice(&(w0_bits | SPILL_SIGN_BIT).to_le_bytes());
                    self.payload.extend_from_slice(&l_bits.to_le_bytes());
                    self.payload.extend_from_slice(&delta.to_le_bytes());
                } else {
                    self.payload.extend_from_slice(&w0_bits.to_le_bytes());
                    self.payload.extend_from_slice(&l_bits.to_le_bytes());
                    self.payload.extend_from_slice(&s.z.to_le_bytes());
                }
            }
        }
    }

    pub(crate) fn push_loop_wits(&mut self, wits: &[ParamLoopExcursionWit]) {
        push_var_u32(&mut self.payload, wits.len() as u32);
        for lw in wits {
            self.payload.extend_from_slice(&lw.z.to_le_bytes());
            self.payload.extend_from_slice(&lw.qi.to_le_bytes());
            self.payload.extend_from_slice(&lw.pi.to_le_bytes());
            self.payload.extend_from_slice(&lw.w0.to_le_bytes());
            self.payload.extend_from_slice(&lw.l.to_le_bytes());
        }
    }

    pub(crate) fn finish_supernode(&mut self) {
        for &off in &self.rank_offs {
            self.payload.extend_from_slice(&off.to_le_bytes());
        }
        let len = (self.payload.len() - self.cur_start) as u32;
        self.dir.push((self.cur_sn, self.cur_start as u32, len));
    }

    pub(crate) fn flush_to_shard(&mut self, chunk_root: u32, shard: &mut ParamShardWriter) -> Result<()> {
        self.dir.sort_unstable_by_key(|&(sn_id, _, _)| sn_id);
        for &(sn_id, off, len) in &self.dir {
            self.payload.extend_from_slice(&sn_id.to_le_bytes());
            self.payload.extend_from_slice(&off.to_le_bytes());
            self.payload.extend_from_slice(&len.to_le_bytes());
        }
        let count = self.dir.len() as u32;
        self.payload.extend_from_slice(&count.to_le_bytes());
        shard.write_chunk(chunk_root, &self.payload)
    }
}

pub(crate) enum ShardRead {
    Memory(Vec<u8>),
    Disk {
        file: File,
        #[cfg(not(unix))]
        path: PathBuf,
        written: u64,
        tracker: Arc<SpillDiskTracker>,
    },
}

pub(crate) struct ParamLoadedChunk {
    bytes: Vec<u8>,
    dir_start: usize,
    n_sns: usize,
}

impl ParamLoadedChunk {
    fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() >= 4, "truncated param spill chunk");
        let len = bytes.len();
        let n_sns = u32::from_le_bytes(bytes[len - 4..len].try_into().unwrap()) as usize;
        let dir_bytes = n_sns.checked_mul(12).context("param spill chunk dir overflow")?;
        ensure!(len >= 4 + dir_bytes, "truncated param spill chunk directory");
        let dir_start = len - 4 - dir_bytes;
        Ok(Self { bytes, dir_start, n_sns })
    }

    #[inline]
    pub(crate) fn supernode_record(&self, sn_id: u32) -> &[u8] {
        let mut lo = 0usize;
        let mut hi = self.n_sns;
        while lo < hi {
            let mid = (lo + hi) >> 1;
            let p = self.dir_start + mid * 12;
            let id = u32::from_le_bytes(self.bytes[p..p + 4].try_into().unwrap());
            if id < sn_id {
                lo = mid + 1;
            } else if id > sn_id {
                hi = mid;
            } else {
                let off = u32::from_le_bytes(self.bytes[p + 4..p + 8].try_into().unwrap()) as usize;
                let rlen = u32::from_le_bytes(self.bytes[p + 8..p + 12].try_into().unwrap()) as usize;
                return &self.bytes[off..off + rlen];
            }
        }
        panic!("supernode {sn_id} missing from loaded param chunk");
    }
}

pub(crate) struct ParamSpillReader {
    shards: Vec<ShardRead>,
    locs: Vec<ChunkLoc>,
}

impl ParamSpillReader {
    pub(crate) fn new(shards: Vec<ShardRead>, mut locs: Vec<ChunkLoc>) -> Self {
        locs.sort_unstable_by_key(|l| l.chunk_root);
        Self { shards, locs }
    }

    pub(crate) fn load_chunk(&self, chunk_root: u32) -> Result<ParamLoadedChunk> {
        let idx = self
            .locs
            .binary_search_by_key(&chunk_root, |l| l.chunk_root)
            .map_err(|_| anyhow::anyhow!("chunk_root {chunk_root} missing from ParamSpillReader"))?;
        let loc = self.locs[idx];
        let len = loc.len as usize;
        let mut buf = vec![0u8; len];
        match &self.shards[loc.shard_id as usize] {
            ShardRead::Memory(mem) => {
                let start = loc.offset as usize;
                buf.copy_from_slice(&mem[start..start + len]);
            }
            ShardRead::Disk { file, .. } => {
                #[cfg(unix)]
                file.read_exact_at(&mut buf, loc.offset)?;
                #[cfg(not(unix))]
                {
                    use std::io::Seek;
                    let mut f = file.try_clone()?;
                    f.seek(std::io::SeekFrom::Start(loc.offset))?;
                    f.read_exact(&mut buf)?;
                }
            }
        }
        ParamLoadedChunk::from_bytes(buf)
    }

    pub(crate) fn unlink_all(self) {
        for s in self.shards {
            if let ShardRead::Disk {
                file,
                #[cfg(not(unix))]
                path,
                written,
                tracker,
            } = s
            {
                drop(file);
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
                tracker.sub(written);
            }
        }
    }
}

/// Zero-allocation flat CSR buffer holding one decoded rank's Phase-1 basic entries.
#[derive(Default)]
pub(crate) struct DecodedRankFlat {
    pub(crate) up_arc_off: Vec<u32>,
    pub(crate) dn_arc_off: Vec<u32>,
    pub(crate) up_entries: Vec<FlatEntryMeta>,
    pub(crate) dn_entries: Vec<FlatEntryMeta>,
    pub(crate) up_segs: Vec<WitSegF32>,
    pub(crate) dn_segs: Vec<WitSegF32>,
    pub(crate) loop_wits: Vec<ParamLoopExcursionWit>,
}

impl DecodedRankFlat {
    pub(crate) fn decode_rank(&mut self, sn_bytes: &[u8], k: usize, j: usize, pivot_rank: u32, du: usize) {
        self.up_arc_off.clear();
        self.dn_arc_off.clear();
        self.up_entries.clear();
        self.dn_entries.clear();
        self.up_segs.clear();
        self.dn_segs.clear();
        self.loop_wits.clear();

        let table_start = sn_bytes.len() - k * 4;
        let mut cur = u32::from_le_bytes(sn_bytes[table_start + j * 4..table_start + (j + 1) * 4].try_into().unwrap()) as usize;

        #[inline(always)]
        fn read_spill_seg(sn_bytes: &[u8], cur: &mut usize, pivot_rank: u32) -> WitSegF32 {
            let w0_raw = u32::from_le_bytes(sn_bytes[*cur..*cur + 4].try_into().unwrap());
            let l_raw = u32::from_le_bytes(sn_bytes[*cur + 4..*cur + 8].try_into().unwrap());
            *cur += 8;
            if (l_raw & SPILL_SIGN_BIT) != 0 {
                WitSegF32 {
                    w0: f32::from_bits(w0_raw),
                    l: f32::from_bits(l_raw & !SPILL_SIGN_BIT),
                    z: WIT_DIRECT,
                }
            } else if (w0_raw & SPILL_SIGN_BIT) != 0 {
                let delta = u16::from_le_bytes(sn_bytes[*cur..*cur + 2].try_into().unwrap());
                *cur += 2;
                WitSegF32 {
                    w0: f32::from_bits(w0_raw & !SPILL_SIGN_BIT),
                    l: f32::from_bits(l_raw),
                    z: pivot_rank - u32::from(delta),
                }
            } else {
                let z = u32::from_le_bytes(sn_bytes[*cur..*cur + 4].try_into().unwrap());
                *cur += 4;
                WitSegF32 {
                    w0: f32::from_bits(w0_raw),
                    l: f32::from_bits(l_raw),
                    z,
                }
            }
        }

        self.up_arc_off.push(0);
        self.dn_arc_off.push(0);
        for _ in 0..du {
            let up_cnt = read_var_u32(sn_bytes, &mut cur) as usize;
            for _ in 0..up_cnt {
                let (a, b, ns) = read_spill_port_and_nsegs(sn_bytes, &mut cur);
                let seg_start = self.up_segs.len() as u32;
                for _ in 0..ns {
                    self.up_segs.push(read_spill_seg(sn_bytes, &mut cur, pivot_rank));
                }
                self.up_entries.push(FlatEntryMeta { a, b, seg_start, seg_len: ns });
            }
            self.up_arc_off.push(self.up_entries.len() as u32);

            let dn_cnt = read_var_u32(sn_bytes, &mut cur) as usize;
            for _ in 0..dn_cnt {
                let (a, b, ns) = read_spill_port_and_nsegs(sn_bytes, &mut cur);
                let seg_start = self.dn_segs.len() as u32;
                for _ in 0..ns {
                    self.dn_segs.push(read_spill_seg(sn_bytes, &mut cur, pivot_rank));
                }
                self.dn_entries.push(FlatEntryMeta { a, b, seg_start, seg_len: ns });
            }
            self.dn_arc_off.push(self.dn_entries.len() as u32);
        }

        let lw_cnt = read_var_u32(sn_bytes, &mut cur) as usize;
        self.loop_wits.reserve(lw_cnt);
        for _ in 0..lw_cnt {
            let z = u32::from_le_bytes(sn_bytes[cur..cur + 4].try_into().unwrap());
            let qi = u16::from_le_bytes(sn_bytes[cur + 4..cur + 6].try_into().unwrap());
            let pi = u16::from_le_bytes(sn_bytes[cur + 6..cur + 8].try_into().unwrap());
            let w0 = f32::from_le_bytes(sn_bytes[cur + 8..cur + 12].try_into().unwrap());
            let l = f32::from_le_bytes(sn_bytes[cur + 12..cur + 16].try_into().unwrap());
            cur += 16;
            self.loop_wits.push(ParamLoopExcursionWit { z, qi, pi, w0, l });
        }
    }
}

// ============================================================================
// Phase-2 -> Phase-3 `SWTTCH03` Pos-Range Output Buckets & Streaming Assembly
// ============================================================================

enum BucketSinkV3 {
    Memory(Vec<u8>),
    Disk {
        file: File,
        #[cfg(not(unix))]
        path: PathBuf,
        bytes: u64,
    },
}

/// Shared byte-balanced `pos`-range output buckets for `SWTTCH03` streaming assembly.
pub(crate) struct OutputBucketsV3 {
    bounds: Vec<usize>,
    buckets: Vec<Mutex<BucketSinkV3>>,
    pub(crate) hot_raw_bytes: AtomicU64,
    pub(crate) cold_raw_bytes: AtomicU64,
    pub(crate) empty_dirs: AtomicU64,
    pub(crate) single_dirs: AtomicU64,
    pub(crate) multi_dirs: AtomicU64,
    pub(crate) total_up_entries: AtomicU64,
    pub(crate) total_down_entries: AtomicU64,
    pub(crate) total_up_segments: AtomicU64,
    pub(crate) total_down_segments: AtomicU64,
    pub(crate) pruned_entries: AtomicU64,
    pub(crate) pruned_dirs: AtomicU64,
    pub(crate) wide_ports: AtomicU64,
    pub(crate) long_arcs: AtomicU64,
    pub(crate) loop_nodes: AtomicU64,
    pub(crate) loop_entries: AtomicU64,
    pub(crate) loop_segments: AtomicU64,
    pub(crate) tracker: Arc<SpillDiskTracker>,
}

impl OutputBucketsV3 {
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
                    80u64
                        .saturating_add(du.saturating_mul(48))
                        .saturating_add(deg.saturating_mul(deg).saturating_mul(4))
                } else {
                    40u64.saturating_add(du.saturating_mul(32))
                };
                est_bytes[pos] = est.min(u64::from(u32::MAX)) as u32;
            }
            compute_v2_bucket_bounds(&est_bytes, hot_count, V3_MAX_HOT_BUCKETS, V3_MAX_COLD_BUCKETS, V3_TARGET_BUCKET_BYTES)
        };
        let total_buckets = bounds.len().saturating_sub(1);
        let mut buckets = Vec::with_capacity(total_buckets);
        for b in 0..total_buckets {
            let sink = match spill_dir {
                None => BucketSinkV3::Memory(Vec::new()),
                Some(dir) => {
                    let path = dir.join(format!("out-v3-bucket-{b:02}.tmp"));
                    let file = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .with_context(|| format!("creating V3 output bucket {}", path.display()))?;
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&path);
                    BucketSinkV3::Disk {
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
            total_up_segments: AtomicU64::new(0),
            total_down_segments: AtomicU64::new(0),
            pruned_entries: AtomicU64::new(0),
            pruned_dirs: AtomicU64::new(0),
            wide_ports: AtomicU64::new(0),
            long_arcs: AtomicU64::new(0),
            loop_nodes: AtomicU64::new(0),
            loop_entries: AtomicU64::new(0),
            loop_segments: AtomicU64::new(0),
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
            BucketSinkV3::Memory(buf) => buf.extend_from_slice(data),
            BucketSinkV3::Disk { file, bytes, .. } => {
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
        let old = std::mem::replace(&mut *guard, BucketSinkV3::Memory(Vec::new()));
        drop(guard);
        match old {
            BucketSinkV3::Memory(buf) => Ok(buf),
            BucketSinkV3::Disk {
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

    pub(crate) fn drop_all_buckets(&self) {
        for b in 0..self.buckets.len() {
            let mut guard = self.buckets[b].lock().unwrap_or_else(|e| e.into_inner());
            let old = std::mem::replace(&mut *guard, BucketSinkV3::Memory(Vec::new()));
            drop(guard);
            if let BucketSinkV3::Disk {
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
            up_segments: self.total_up_segments.load(Ordering::Relaxed),
            down_segments: self.total_down_segments.load(Ordering::Relaxed),
            loop_segments: self.loop_segments.load(Ordering::Relaxed),
        }
    }
}

/// Per-worker buffered writer into [`OutputBucketsV3`].
pub(crate) struct BucketWriterV3 {
    bufs: Vec<Vec<u8>>,
    hot_raw_bytes: u64,
    cold_raw_bytes: u64,
    empty_dirs: u64,
    single_dirs: u64,
    multi_dirs: u64,
    up_entries: u64,
    down_entries: u64,
    up_segments: u64,
    down_segments: u64,
    pruned_entries: u64,
    pruned_dirs: u64,
    wide_ports: u64,
    long_arcs: u64,
    loop_nodes: u64,
    loop_entries: u64,
    loop_segments: u64,
}

impl BucketWriterV3 {
    pub(crate) fn new(num_buckets: usize) -> Self {
        Self {
            bufs: vec![Vec::new(); num_buckets],
            hot_raw_bytes: 0,
            cold_raw_bytes: 0,
            empty_dirs: 0,
            single_dirs: 0,
            multi_dirs: 0,
            up_entries: 0,
            down_entries: 0,
            up_segments: 0,
            down_segments: 0,
            pruned_entries: 0,
            pruned_dirs: 0,
            wide_ports: 0,
            long_arcs: 0,
            loop_nodes: 0,
            loop_entries: 0,
            loop_segments: 0,
        }
    }

    #[inline]
    pub(crate) fn add_pruned(&mut self, entries: u64, dirs: u64) {
        self.pruned_entries += entries;
        self.pruned_dirs += dirs;
    }

    pub(crate) fn write_record(&mut self, pos: u32, is_hot: bool, rec_bytes: &[u8], dir_stats: VertexV3DirStats, shared: &OutputBucketsV3) -> Result<()> {
        let rec_len = u32::try_from(rec_bytes.len()).context("single SWTTCH03 record exceeds 4 GiB")?;
        if is_hot {
            debug_assert_eq!(rec_bytes.len() % 4, 0, "SWTTCH03 hot record must be 4-byte padded");
            self.hot_raw_bytes += u64::from(rec_len);
        } else {
            self.cold_raw_bytes += u64::from(rec_len);
        }
        self.empty_dirs += dir_stats.empty_dirs;
        self.single_dirs += dir_stats.single_dirs;
        self.multi_dirs += dir_stats.multi_dirs;
        self.up_entries += dir_stats.up_entries;
        self.down_entries += dir_stats.down_entries;
        self.up_segments += dir_stats.up_segments;
        self.down_segments += dir_stats.down_segments;
        self.wide_ports += dir_stats.wide_ports;
        self.long_arcs += dir_stats.long_arcs;
        self.loop_nodes += dir_stats.loop_nodes;
        self.loop_entries += dir_stats.loop_entries;
        self.loop_segments += dir_stats.loop_segments;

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

    pub(crate) fn flush_all(&mut self, shared: &OutputBucketsV3) -> Result<()> {
        for (b, buf) in self.bufs.iter_mut().enumerate() {
            if !buf.is_empty() {
                shared.append_bucket(b, buf)?;
                buf.clear();
            }
        }
        macro_rules! flush_field {
            ($src:expr, $dst:expr) => {
                if $src > 0 {
                    $dst.fetch_add($src, Ordering::Relaxed);
                    $src = 0;
                }
            };
        }
        flush_field!(self.hot_raw_bytes, shared.hot_raw_bytes);
        flush_field!(self.cold_raw_bytes, shared.cold_raw_bytes);
        flush_field!(self.empty_dirs, shared.empty_dirs);
        flush_field!(self.single_dirs, shared.single_dirs);
        flush_field!(self.multi_dirs, shared.multi_dirs);
        flush_field!(self.up_entries, shared.total_up_entries);
        flush_field!(self.down_entries, shared.total_down_entries);
        flush_field!(self.up_segments, shared.total_up_segments);
        flush_field!(self.down_segments, shared.total_down_segments);
        flush_field!(self.pruned_entries, shared.pruned_entries);
        flush_field!(self.pruned_dirs, shared.pruned_dirs);
        flush_field!(self.wide_ports, shared.wide_ports);
        flush_field!(self.long_arcs, shared.long_arcs);
        flush_field!(self.loop_nodes, shared.loop_nodes);
        flush_field!(self.loop_entries, shared.loop_entries);
        flush_field!(self.loop_segments, shared.loop_segments);
        Ok(())
    }
}

fn index_v3_bucket_records(bytes: &[u8], p_lo: usize, p_hi: usize, entries: &mut Vec<(u64, u32)>) -> Result<()> {
    let range_len = p_hi - p_lo;
    entries.clear();
    entries.resize(range_len, (u64::MAX, 0));
    let mut cur = 0usize;
    let total = bytes.len();
    while cur < total {
        ensure!(cur + 8 <= total, "truncated V3 bucket record header");
        let pos = u32::from_le_bytes(bytes[cur..cur + 4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(bytes[cur + 4..cur + 8].try_into().unwrap());
        cur += 8;
        ensure!(pos >= p_lo && pos < p_hi, "V3 record pos {pos} outside bucket [{p_lo}..{p_hi})");
        let end = cur.checked_add(len as usize).context("V3 bucket record length overflow")?;
        ensure!(end <= total, "truncated V3 bucket record payload at pos {pos}");
        ensure!(entries[pos - p_lo].0 == u64::MAX, "duplicate V3 record emitted for pos {pos}");
        entries[pos - p_lo] = (cur as u64, len);
        cur = end;
    }
    Ok(())
}

/// Streams all `pos`-range V3 buckets in a single pass directly into an atomic
/// staged `SWTTCH03` file with a 4 KiB-aligned `records` section.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pack_to_swttch03_file(
    path: &Path,
    g: &Graph,
    h: &Hierarchy,
    hierarchy_id: &str,
    profile: &Profile,
    spec: &ParametricSpec,
    hot_min: u32,
    hot_count: usize,
    hot_ranks: Vec<u32>,
    hot_rank_pos: Vec<u32>,
    buckets: OutputBucketsV3,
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
    let records_len = hot_bytes.checked_add(cold_raw_bytes).context("SWTTCH03 records size overflow")?;
    let counts = buckets.counts(m);

    let mut sw = Writer::staged(path, MAGIC_V3, 7)?;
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
            index_v3_bucket_records(&bytes, p_lo, p_hi, &mut entries)?;

            for pos in p_lo..p_hi {
                if ((pos - p_lo) & 16_383) == 0 && stop() {
                    buckets.drop_all_buckets();
                    return Ok(None);
                }
                if pos == hot_count && !padded_hot {
                    ensure!(
                        cur_off == hot_raw_bytes,
                        "SWTTCH03 hot byte mismatch before cold tail ({cur_off} != {hot_raw_bytes})"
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
                let rel = u32::try_from(cur_off - block_base).context("SWTTCH03 64-record block exceeds 4 GiB")?;
                w_rec_rel.write_u32(rel)?;

                let (off, len) = entries[pos - p_lo];
                ensure!(off != u64::MAX, "missing SWTTCH03 record at pos {pos}");
                let s = off as usize;
                let e = s + len as usize;
                w_records.write_bytes(&bytes[s..e])?;
                cur_off += u64::from(len);
            }
        }

        if !padded_hot {
            ensure!(
                cur_off == hot_raw_bytes,
                "SWTTCH03 hot byte mismatch at end of records ({cur_off} != {hot_raw_bytes})"
            );
            if hot_bytes > cur_off {
                w_records.write_zeros((hot_bytes - cur_off) as usize)?;
                cur_off = hot_bytes;
            }
        }

        ensure!(cur_off == records_len, "SWTTCH03 total records byte mismatch ({cur_off} != {records_len})");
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
    let meta_bytes = build_meta_bytes_v3(
        &meta_owned,
        g,
        hierarchy_id,
        profile,
        spec,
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
        format: 3,
        hot_count: hot_count as u64,
        hot_raw_bytes,
        hot_bytes,
    }))
}

/// Discards all `SWTTCH03` buckets cleanly and returns exact [`WriteReport`]
/// stats for `--dry-run`.
pub(crate) fn pack_v3_to_discard(
    h: &Hierarchy,
    hot_count: usize,
    buckets: OutputBucketsV3,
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
        format: 3,
        hot_count: hot_count as u64,
        hot_raw_bytes,
        hot_bytes,
    }))
}
