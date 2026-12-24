//! `SWTTCH02` hybrid hot/cold junction-grouped Turn-Table CCH format:
//! - Hybrid topological record ordering (`Hot: desc sub_size, desc rank` + `Cold: desc rank`)
//! - Closed-form `O(log hot_count)` `rank -> pos` lookup
//! - 4-byte-aligned zero-copy Hot records (with embedded closed turn matrix `T^*_v`)
//! - Byte-packed Cold records (LEB128 descending `up_head_pos` gaps, omitted `WIT_DIRECT`
//!   witnesses, LEB128 `z_pos - x_pos` shortcut & loop-excursion witnesses)
//! - Strict panic-free verification (`validate_v2_deep`) and `hot_pin_ranges()` for pinning.

use super::super::Hierarchy;
use super::LoopEntry;
use super::customize::front::WIT_DIRECT;
use super::customize::spill::{LoopExcursionWit, WitEntry};
use crate::graph::{Graph, NONE};
use crate::sections::MappedSlice;
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

/// Records per `block_off` addressing block (`64`).
pub(crate) const V2_BLOCK_SHIFT: usize = 6;
pub(crate) const V2_BLOCK_SIZE: usize = 1 << V2_BLOCK_SHIFT;
pub(crate) const V2_BLOCK_MASK: usize = V2_BLOCK_SIZE - 1;
/// Page alignment boundary (4 KiB) for the `records` section and `hot_bytes`.
pub(crate) const V2_PAGE_ALIGN: usize = 4096;

/// `flags_deg` bitfields shared by hot and cold records.
pub(crate) const DEG_MASK: u8 = 0x07;
pub(crate) const FLAG_PARENT_INLINE: u8 = 0x08;
pub(crate) const FLAG_HAS_LOOPS: u8 = 0x10;
pub(crate) const FLAG_LONG_ARC: u8 = 0x20;
pub(crate) const FLAG_WIDE_PORTS: u8 = 0x40;
pub(crate) const FLAG_LARGE_COUNTS: u8 = 0x80;

/// 1-byte port code bitfields.
pub(crate) const PORT_SHORTCUT_BIT: u8 = 0x80;
pub(crate) const PORT_VALUE_MASK: u8 = 0x7F;
pub(crate) const PORT_WIDE_ESCAPE: u8 = 0x7F;
/// Escape byte for wide `(p, q)` compact loop entries.
pub(crate) const LOOP_WIDE_ESCAPE: u8 = 0xFF;

/// Contiguous mapped byte slices forming the hot working set of a `SWTTCH02`
/// sidecar, ready to be locked or prefaulted by `sidewinder pin`.
#[derive(Clone, Copy, Debug)]
pub struct V2PinRanges<'a> {
    pub hot_ranks: &'a [u8],
    pub hot_rank_pos: &'a [u8],
    pub block_off: &'a [u8],
    pub rec_rel: &'a [u8],
    pub records: &'a [u8],
}

impl<'a> V2PinRanges<'a> {
    /// Returns all five named slices forming the pinned hot working set.
    pub fn as_slices(&self) -> [(&'static str, &'a [u8]); 5] {
        [
            ("hot_ranks", self.hot_ranks),
            ("hot_rank_pos", self.hot_rank_pos),
            ("block_off", self.block_off),
            ("rec_rel", self.rec_rel),
            ("records", self.records),
        ]
    }

    /// Total bytes across all five pinned slices.
    pub fn total_bytes(&self) -> usize {
        self.hot_ranks.len() + self.hot_rank_pos.len() + self.block_off.len() + self.rec_rel.len() + self.records.len()
    }
}

/// Memory-mapped (or owned) `SWTTCH02` section payload inside [`super::TurnTable`].
pub(crate) struct V2Data {
    pub(crate) n: usize,
    pub(crate) hot_min: u32,
    pub(crate) hot_count: usize,
    pub(crate) hot_raw_bytes: usize,
    pub(crate) hot_bytes: usize,
    pub(crate) hot_ranks: MappedSlice<u32>,
    pub(crate) hot_rank_pos: MappedSlice<u32>,
    pub(crate) block_off: MappedSlice<u64>,
    pub(crate) rec_rel: MappedSlice<u32>,
    pub(crate) records: MappedSlice<u8>,
}

impl V2Data {
    /// Exact `O(log hot_count)` mapping from CH rank `r` to `SWTTCH02` record position `pos`.
    #[inline]
    pub(crate) fn rank_to_pos(&self, r: u32) -> u32 {
        rank_to_pos_lookup(self.n, &self.hot_ranks, &self.hot_rank_pos, r)
    }

    /// Whether record position `pos` lies in the 4-byte-aligned hot prefix.
    #[inline(always)]
    pub(crate) fn is_hot(&self, pos: u32) -> bool {
        (pos as usize) < self.hot_count
    }

    /// Byte range `[start, end)` inside `self.records` for record `pos`.
    #[inline(always)]
    pub(crate) fn record_range(&self, pos: u32) -> (usize, usize) {
        let p = pos as usize;
        let b = p >> V2_BLOCK_SHIFT;
        let base = self.block_off[b];
        let start = (base + u64::from(self.rec_rel[p])) as usize;
        let end = if ((p + 1) & V2_BLOCK_MASK) == 0 || p + 1 == self.n {
            self.block_off[b + 1] as usize
        } else {
            (base + u64::from(self.rec_rel[p + 1])) as usize
        };
        (start, end)
    }

    /// Panic-free bounds-checked byte range `[start, end)` inside `self.records` for `pos`.
    #[inline(always)]
    pub(crate) fn record_range_checked(&self, pos: u32) -> Option<(usize, usize)> {
        let p = pos as usize;
        if p >= self.n {
            return None;
        }
        let b = p >> V2_BLOCK_SHIFT;
        let base = *self.block_off.get(b)?;
        let start_u64 = base.checked_add(u64::from(*self.rec_rel.get(p)?))?;
        let end_u64 = if ((p + 1) & V2_BLOCK_MASK) == 0 || p + 1 == self.n {
            *self.block_off.get(b + 1)?
        } else {
            base.checked_add(u64::from(*self.rec_rel.get(p + 1)?))?
        };
        let start = usize::try_from(start_u64).ok()?;
        let end = usize::try_from(end_u64).ok()?;
        if start <= end && end <= self.records.len() {
            Some((start, end))
        } else {
            None
        }
    }

    /// Panic-free raw bytes for record `pos`.
    #[inline(always)]
    pub(crate) fn record_bytes_checked(&self, pos: u32) -> Option<&[u8]> {
        let (start, end) = self.record_range_checked(pos)?;
        self.records.get(start..end)
    }

    /// Panic-free graph junction id (`node_id`) embedded at byte `+0` of record `pos`.
    /// Rejects out-of-range ids (`>= self.n`) so lazy-loaded corrupt files never panic.
    #[inline(always)]
    pub(crate) fn record_node_id(&self, pos: u32) -> Option<u32> {
        let slice = self.record_bytes_checked(pos)?;
        let head = slice.get(0..4)?;
        let nid = u32::from_le_bytes(head.try_into().unwrap());
        (usize::try_from(nid).ok()? < self.n).then_some(nid)
    }

    /// Panic-free `FLAG_HAS_LOOPS` check on byte `+4` of record `pos`.
    #[inline(always)]
    pub(crate) fn record_has_loops(&self, pos: u32) -> bool {
        self.record_bytes_checked(pos)
            .and_then(|s| s.get(4))
            .is_some_and(|&f| (f & FLAG_HAS_LOOPS) != 0)
    }

    /// Panic-free header-only junction degree lookup (zero `.swmap` reads).
    #[inline(always)]
    pub(crate) fn record_deg(&self, pos: u32) -> Option<usize> {
        let slice = self.record_bytes_checked(pos)?;
        let flags_deg = *slice.get(4)?;
        let d3 = usize::from(flags_deg & DEG_MASK);
        if d3 < 7 {
            return Some(d3);
        }
        let parent_inline = usize::from((flags_deg & FLAG_PARENT_INLINE) != 0);
        let off = if self.is_hot(pos) {
            12 + parent_inline * 4
        } else {
            let has_loops = usize::from((flags_deg & FLAG_HAS_LOOPS) != 0);
            6 + parent_inline * 4 + has_loops * 2
        };
        let b = slice.get(off..off + 2)?;
        Some(usize::from(u16::from_le_bytes(b.try_into().unwrap())))
    }

    /// Panic-free elimination-tree `parent_pos` lookup (zero `.hier` reads).
    #[inline]
    pub(crate) fn record_parent_pos(&self, pos: u32) -> Option<u32> {
        let slice = self.record_bytes_checked(pos)?;
        let flags_deg = *slice.get(4)?;
        let live_up_u8 = *slice.get(5)?;
        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        if self.is_hot(pos) {
            if slice.len() < 12 {
                return None;
            }
            if parent_inline {
                let p = u32::from_le_bytes(slice.get(12..16)?.try_into().unwrap());
                return (p == NONE || p < pos).then_some(p);
            }
            if live_up_u8 == 0 {
                return Some(NONE);
            }
            let mut cur = 12usize;
            let mut deg = usize::from(flags_deg & DEG_MASK);
            let mut live_up = usize::from(live_up_u8);
            if large_counts {
                let n_loops_u8 = slice[6];
                let n_loop_wits_u8 = slice[7];
                let tot_up_u16 = u16::from_le_bytes([slice[8], slice[9]]);
                let tot_dn_u16 = u16::from_le_bytes([slice[10], slice[11]]);
                if deg == 7 {
                    deg = usize::from(u16::from_le_bytes(slice.get(cur..cur + 2)?.try_into().unwrap()));
                    cur += 2;
                }
                if live_up == 255 {
                    live_up = usize::from(u16::from_le_bytes(slice.get(cur..cur + 2)?.try_into().unwrap()));
                    cur += 2;
                }
                if n_loops_u8 == 255 {
                    cur += 2;
                }
                if n_loop_wits_u8 == 255 {
                    cur += 2;
                }
                if tot_up_u16 == 65535 {
                    cur += 4;
                }
                if tot_dn_u16 == 65535 {
                    cur += 4;
                }
                cur = (cur + 3) & !3;
            }
            if live_up == 0 {
                return Some(NONE);
            }
            let t_star_bytes = deg.checked_mul(deg)?.checked_mul(4)?;
            let last_head_off = cur.checked_add(t_star_bytes)?.checked_add(live_up.checked_sub(1)?.checked_mul(4)?)?;
            let b = slice.get(last_head_off..last_head_off + 4)?;
            let p = u32::from_le_bytes(b.try_into().unwrap());
            (p == NONE || p < pos).then_some(p)
        } else {
            if parent_inline {
                let p = u32::from_le_bytes(slice.get(6..10)?.try_into().unwrap());
                return (p == NONE || p < pos).then_some(p);
            }
            if live_up_u8 == 0 {
                return Some(NONE);
            }
            let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
            let mut cur = 6usize;
            let (n_loops_u8, n_loop_wits_u8) = if has_loops {
                let nl = *slice.get(cur)?;
                let nlw = *slice.get(cur + 1)?;
                cur += 2;
                (nl, nlw)
            } else {
                (0, 0)
            };
            if large_counts {
                if (flags_deg & DEG_MASK) == 7 {
                    cur += 2;
                }
                if live_up_u8 == 255 {
                    cur += 2;
                }
                if has_loops && n_loops_u8 == 255 {
                    cur += 2;
                }
                if has_loops && n_loop_wits_u8 == 255 {
                    cur += 2;
                }
            }
            let gap = decode_uleb128(slice, &mut cur)?;
            if gap == 0 || gap > pos {
                return None;
            }
            Some(pos - gap)
        }
    }

    /// Zero-copy climb view over a 4-byte-aligned hot record (`pos < hot_count`).
    /// Never dereferences unpack-only fields (`up_mids`, `down_mids`, `loop_wits`, `loops`).
    #[inline]
    pub(crate) fn hot_climb(&self, pos: u32) -> Option<HotClimbView<'_>> {
        if !self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        HotClimbView::parse(pos, self.n as u32, raw)
    }

    /// Decodes the climb payload of a cold record (`pos >= hot_count`) into `buf`
    /// without decoding witness varints (`up_mids_delta`, `down_mids_delta`, `loop_wits_delta`).
    #[inline]
    pub(crate) fn cold_climb<'a>(&'a self, pos: u32, buf: &'a mut ColdClimbBuf) -> Option<ColdClimbView<'a>> {
        if self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        ColdClimbView::parse(pos, self.n as u32, raw, buf)
    }

    /// Returns `(n_loops, loops_bytes)` for a cold record with `FLAG_HAS_LOOPS`,
    /// or `None` if hot, loop-free, or malformed.
    pub(crate) fn cold_loops_bytes(&self, pos: u32) -> Option<(usize, &[u8])> {
        if self.is_hot(pos) {
            return None;
        }
        let bytes = self.record_bytes_checked(pos)?;
        let flags_deg = *bytes.get(4)?;
        if (flags_deg & FLAG_HAS_LOOPS) == 0 {
            return None;
        }
        let live_up_u8 = *bytes.get(5)?;
        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 6usize;
        if parent_inline {
            cur += 4;
        }
        let mut n_loops = usize::from(*bytes.get(cur)?);
        let n_loop_wits_u8 = *bytes.get(cur + 1)?;
        cur += 2;
        let mut live_up = usize::from(live_up_u8);
        if large_counts {
            if (flags_deg & DEG_MASK) == 7 {
                cur += 2;
            }
            if live_up == 255 {
                live_up = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loops == 255 {
                n_loops = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loop_wits_u8 == 255 {
                cur += 2;
            }
        }
        for _ in 0..live_up {
            decode_uleb128(bytes, &mut cur)?;
        }
        let arc_lens_raw = bytes.get(cur..cur.checked_add(live_up)?)?;
        cur += live_up;
        let mut tot_up = 0usize;
        let mut tot_dn = 0usize;
        if !has_long_arc {
            for &b in arc_lens_raw {
                tot_up += usize::from(b & 0x0F);
                tot_dn += usize::from(b >> 4);
            }
        } else {
            for &b in arc_lens_raw {
                let uc = if (b & 0x0F) == 15 {
                    read_long_arc_ext_opt(bytes, &mut cur)?
                } else {
                    usize::from(b & 0x0F)
                };
                let dc = if (b >> 4) == 15 {
                    read_long_arc_ext_opt(bytes, &mut cur)?
                } else {
                    usize::from(b >> 4)
                };
                tot_up = tot_up.checked_add(uc)?;
                tot_dn = tot_dn.checked_add(dc)?;
            }
        }
        let up_ports = bytes.get(cur..cur.checked_add(tot_up)?)?;
        cur += tot_up;
        let dn_ports = bytes.get(cur..cur.checked_add(tot_dn)?)?;
        cur += tot_dn;
        if has_wide_ports {
            let n_wide = count_wide_ports(up_ports) + count_wide_ports(dn_ports);
            cur = cur.checked_add(n_wide.checked_mul(4)?)?;
        }
        cur = cur.checked_add(tot_up.checked_add(tot_dn)?.checked_mul(4)?)?;
        if cur > bytes.len() {
            return None;
        }
        Some((n_loops, &bytes[cur..]))
    }

    /// Resolves the witness `mid_pos` (`NONE` for `WIT_DIRECT`) for entry `(a, b, expected_w)`
    /// stored on record `x_pos` toward higher ancestor `y_pos < x_pos`.
    pub(crate) fn resolve_arc_mid(&self, x_pos: u32, y_pos: u32, a: u16, b: u16, expected_w: f32, upward: bool) -> Option<u32> {
        if y_pos >= x_pos {
            return None;
        }
        if self.is_hot(x_pos) {
            let rec = self.hot_climb(x_pos)?;
            let arc_idx = rec.find_arc(y_pos)?;
            let (off, cnt) = rec.arc_entry_range(arc_idx, upward)?;
            let tail = rec.unpack_tail()?;
            let (ports, weights, mids) = if upward {
                (rec.up_ports, rec.up_weights, tail.up_mids)
            } else {
                (rec.down_ports, rec.down_weights, tail.down_mids)
            };
            let has_wide = (rec.flags_deg & FLAG_WIDE_PORTS) != 0;
            let mut wide_cur = if has_wide {
                let before = if upward {
                    count_wide_ports(&rec.up_ports[..off])
                } else {
                    count_wide_ports(rec.up_ports) + count_wide_ports(&rec.down_ports[..off])
                };
                before * 4
            } else {
                0
            };
            let expected_bits = expected_w.to_bits();
            for i in 0..cnt {
                let idx = off + i;
                let (ea, eb, _is_sc) = decode_one_port(ports[idx], tail.wide_ports, &mut wide_cur)?;
                if ea == a && eb == b && weights[idx].to_bits() == expected_bits {
                    return Some(mids[idx]);
                }
            }
            None
        } else {
            let bytes = self.record_bytes_checked(x_pos)?;
            resolve_cold_arc_mid(x_pos, bytes, y_pos, a, b, expected_w, upward)
        }
    }

    /// Contiguous byte slices for the pinned hot working set.
    ///
    /// Includes `rec_rel[..=(hot_count).min(rec_rel.len() - 1)]` so the end-offset
    /// read for the final hot record (`hot_count - 1`) stays resident too.
    pub(crate) fn hot_pin_ranges(&self) -> V2PinRanges<'_> {
        let (block_off_hot, rec_rel_hot): (&[u8], &[u8]) = if self.hot_count == 0 {
            (&[], &[])
        } else {
            let hot_blocks = self.hot_count.div_ceil(V2_BLOCK_SIZE);
            let rel_end = (self.hot_count + 1).min(self.rec_rel.len());
            (
                bytemuck::cast_slice(&self.block_off[..hot_blocks + 1]),
                bytemuck::cast_slice(&self.rec_rel[..rel_end]),
            )
        };
        V2PinRanges {
            hot_ranks: bytemuck::cast_slice(&self.hot_ranks),
            hot_rank_pos: bytemuck::cast_slice(&self.hot_rank_pos),
            block_off: block_off_hot,
            rec_rel: rec_rel_hot,
            records: &self.records[..self.hot_bytes],
        }
    }

    /// Total bytes across all five `SWTTCH02` data sections.
    pub(crate) fn bytes(&self) -> usize {
        self.hot_ranks.len() * 4 + self.hot_rank_pos.len() * 4 + self.block_off.len() * 8 + self.rec_rel.len() * 4 + self.records.len()
    }

    /// Underlying `Arc<Mmap>` if memory-mapped.
    pub(crate) fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        self.block_off
            .mapping()
            .or_else(|| self.rec_rel.mapping())
            .or_else(|| self.records.mapping())
            .or_else(|| self.hot_ranks.mapping())
            .or_else(|| self.hot_rank_pos.mapping())
    }

    /// Whether any external owner holds a handle to the underlying `.tt` mapping.
    pub(crate) fn is_mapping_shared(&self) -> bool {
        let Some(m) = self.mapping() else { return false };
        let internal = usize::from(self.hot_ranks.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.hot_rank_pos.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.block_off.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.rec_rel.mapping().is_some_and(|x| Arc::ptr_eq(x, m)))
            + usize::from(self.records.mapping().is_some_and(|x| Arc::ptr_eq(x, m)));
        Arc::strong_count(m) > internal
    }
}

// ============================================================================
// Hybrid Topological Record Ordering
// ============================================================================

/// Precomputed `SWTTCH02` hybrid ordering (`Hot: desc sub_size, desc rank`
/// followed by `Cold: desc rank`) and its compact `hot_ranks` lookup tables.
pub(crate) struct V2Layout {
    pub(crate) hot_min: u32,
    pub(crate) hot_count: usize,
    /// `rank_to_pos[rank]` = record position `pos in 0..n`.
    pub(crate) rank_to_pos: Vec<u32>,
    /// Strictly ascending CH ranks of all hot junctions (len `hot_count`).
    pub(crate) hot_ranks: Vec<u32>,
    /// `hot_rank_pos[i]` = `pos` (`< hot_count`) of `hot_ranks[i]` (len `hot_count`).
    pub(crate) hot_rank_pos: Vec<u32>,
}

/// Computes the `SWTTCH02` hybrid topological record ordering from `h.parent`.
///
/// Frees `sub_size` before allocating `rank_to_pos` so peak incremental memory
/// stays at `~4*N + 8*hot_count` bytes (`~0.64 GiB` on Europe).
pub(crate) fn compute_v2_layout(h: &Hierarchy, hot_min: u32) -> V2Layout {
    let hot_min = hot_min.max(1);
    let n = h.n_states();

    // 1. Compute elimination-tree subtree sizes bottom-up.
    let mut sub_size = vec![1u32; n];
    for r in 0..n {
        let p = h.parent[r];
        if p != NONE {
            sub_size[p as usize] = sub_size[p as usize].saturating_add(sub_size[r]);
        }
    }

    // 2. Collect hot ranks (`sub_size >= hot_min`) and sort by `(desc sub_size, desc rank)`.
    let mut hot: Vec<u32> = (0..n as u32).filter(|&r| sub_size[r as usize] >= hot_min).collect();
    hot.par_sort_unstable_by(|&a, &b| sub_size[b as usize].cmp(&sub_size[a as usize]).then_with(|| b.cmp(&a)));
    // Free `sub_size` before allocating `rank_to_pos` to minimize peak RAM.
    drop(sub_size);

    // 3. Allocate `rank_to_pos` and assign hot positions `0..hot_count`.
    let hot_count = hot.len();
    let mut rank_to_pos = vec![NONE; n];
    for (pos, &r) in hot.iter().enumerate() {
        rank_to_pos[r as usize] = pos as u32;
    }

    // 4. Build sorted `(hot_ranks, hot_rank_pos)` for closed-form `O(log hot_count)` lookup.
    hot.par_sort_unstable();
    let hot_rank_pos: Vec<u32> = hot.iter().map(|&r| rank_to_pos[r as usize]).collect();
    let hot_ranks = hot;

    // 5. Assign cold positions `hot_count..n` in strictly descending CH rank order.
    let mut next_cold = hot_count as u32;
    for r in (0..n).rev() {
        if rank_to_pos[r] == NONE {
            rank_to_pos[r] = next_cold;
            next_cold += 1;
        }
    }
    debug_assert_eq!(next_cold as usize, n);

    V2Layout {
        hot_min,
        hot_count,
        rank_to_pos,
        hot_ranks,
        hot_rank_pos,
    }
}

/// Closed-form `rank_to_pos` lookup using `(hot_ranks, hot_rank_pos)` without
/// holding a full `4 * n` lookup table.
#[inline]
pub(crate) fn rank_to_pos_lookup(n: usize, hot_ranks: &[u32], hot_rank_pos: &[u32], r: u32) -> u32 {
    debug_assert!((r as usize) < n);
    match hot_ranks.binary_search(&r) {
        Ok(idx) => hot_rank_pos[idx],
        Err(idx) => ((n - 1 - r as usize) + idx) as u32,
    }
}

// ============================================================================
// Primitive Encodings (LEB128, Ports, Arc Lengths, Compact Loops)
// ============================================================================

#[inline(always)]
pub(crate) fn push_uleb128(buf: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Decodes a canonical unsigned LEB128 `u32`, rejecting truncation, overflow
/// past 32 bits, and overlong zero-padded encodings.
#[inline(always)]
pub(crate) fn decode_uleb128(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let b = *bytes.get(*cursor)?;
        *cursor += 1;
        if shift == 28 && (b & 0xF0) != 0 {
            return None;
        }
        if shift > 0 && b == 0 {
            return None;
        }
        result |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

#[inline(always)]
pub(crate) fn pack_v2_port(a: u16, b: u16, is_shortcut: bool) -> u8 {
    let sc = if is_shortcut { PORT_SHORTCUT_BIT } else { 0 };
    if a < 8 && b < 8 {
        sc | ((a as u8) << 3) | (b as u8)
    } else {
        sc | PORT_WIDE_ESCAPE
    }
}

#[inline(always)]
fn push_long_arc_ext(buf: &mut Vec<u8>, cnt: usize) {
    debug_assert!(cnt >= 15);
    if cnt < 255 {
        buf.push(cnt as u8);
    } else {
        buf.push(0xFF);
        buf.extend_from_slice(&(u32::try_from(cnt).expect("arc count exceeds u32::MAX")).to_le_bytes());
    }
}

#[inline(always)]
fn push_compact_loop(buf: &mut Vec<u8>, le: LoopEntry) {
    if le.p < 16 && le.q < 16 && !(le.p == 15 && le.q == 15) {
        buf.push(((le.p as u8) << 4) | (le.q as u8));
    } else {
        buf.push(LOOP_WIDE_ESCAPE);
        buf.extend_from_slice(&le.p.to_le_bytes());
        buf.extend_from_slice(&le.q.to_le_bytes());
    }
    buf.extend_from_slice(&le.w.to_le_bytes());
}

#[inline(always)]
fn pad_to_4(buf: &mut Vec<u8>, base: usize) {
    let rem = (buf.len() - base) & 3;
    if rem != 0 {
        let pad = 4 - rem;
        buf.resize(buf.len() + pad, 0);
    }
}

#[inline(always)]
fn read_u8(bytes: &[u8], cur: &mut usize) -> Result<u8> {
    let b = *bytes.get(*cur).context("unexpected EOF reading u8 in SWTTCH02 record")?;
    *cur += 1;
    Ok(b)
}

#[inline(always)]
fn read_u16(bytes: &[u8], cur: &mut usize) -> Result<u16> {
    let end = cur.checked_add(2).context("u16 offset overflow")?;
    let sl = bytes.get(*cur..end).context("unexpected EOF reading u16 in SWTTCH02 record")?;
    *cur = end;
    Ok(u16::from_le_bytes(sl.try_into().unwrap()))
}

#[inline(always)]
fn read_u32(bytes: &[u8], cur: &mut usize) -> Result<u32> {
    let end = cur.checked_add(4).context("u32 offset overflow")?;
    let sl = bytes.get(*cur..end).context("unexpected EOF reading u32 in SWTTCH02 record")?;
    *cur = end;
    Ok(u32::from_le_bytes(sl.try_into().unwrap()))
}

#[inline(always)]
fn read_f32(bytes: &[u8], cur: &mut usize) -> Result<f32> {
    Ok(f32::from_bits(read_u32(bytes, cur)?))
}

#[inline(always)]
fn take_bytes<'a>(bytes: &'a [u8], cur: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cur.checked_add(len).context("byte slice offset overflow")?;
    let sl = bytes.get(*cur..end).context("unexpected EOF in SWTTCH02 record")?;
    *cur = end;
    Ok(sl)
}

fn take_aligned_slice<'a, T: bytemuck::Pod>(bytes: &'a [u8], cur: &mut usize, count: usize) -> Result<&'a [T]> {
    if count == 0 {
        return Ok(&[]);
    }
    let byte_len = count.checked_mul(std::mem::size_of::<T>()).context("aligned slice byte length overflow")?;
    let end = cur.checked_add(byte_len).context("aligned slice offset overflow")?;
    let raw = bytes.get(*cur..end).context("unexpected EOF reading aligned SWTTCH02 hot slice")?;
    let typed = bytemuck::try_cast_slice(raw).map_err(|e| anyhow::anyhow!("misaligned SWTTCH02 hot slice: {e:?}"))?;
    *cur = end;
    Ok(typed)
}

fn read_long_arc_ext(bytes: &[u8], cur: &mut usize) -> Result<usize> {
    let b = read_u8(bytes, cur)?;
    if b < 0xFF {
        ensure!(b >= 15, "non-canonical long-arc extension byte {b} < 15");
        Ok(usize::from(b))
    } else {
        let v = read_u32(bytes, cur)?;
        ensure!(v >= 255, "non-canonical long-arc u32 extension {v} < 255");
        Ok(v as usize)
    }
}

/// Decodes nibble-packed `arc_lens` (plus optional `arc_long_ext`) into `(uc, dc)` pairs,
/// returning `(tot_up, tot_dn)`.
pub(crate) fn decode_arc_lens_into(
    arc_lens: &[u8],
    has_long_arc: bool,
    ext_bytes: &[u8],
    ext_cur: &mut usize,
    out: &mut Vec<(usize, usize)>,
) -> Result<(usize, usize)> {
    out.clear();
    out.reserve(arc_lens.len());
    let mut tot_up = 0usize;
    let mut tot_dn = 0usize;
    let mut saw_long = false;
    for &b in arc_lens {
        let uc_nib = usize::from(b & 0x0F);
        let dc_nib = usize::from(b >> 4);
        let uc = if uc_nib == 15 {
            ensure!(has_long_arc, "arc_lens nibble 15 without FLAG_LONG_ARC");
            saw_long = true;
            read_long_arc_ext(ext_bytes, ext_cur)?
        } else {
            uc_nib
        };
        let dc = if dc_nib == 15 {
            ensure!(has_long_arc, "arc_lens nibble 15 without FLAG_LONG_ARC");
            saw_long = true;
            read_long_arc_ext(ext_bytes, ext_cur)?
        } else {
            dc_nib
        };
        tot_up = tot_up.checked_add(uc).context("tot_up overflow")?;
        tot_dn = tot_dn.checked_add(dc).context("tot_dn overflow")?;
        out.push((uc, dc));
    }
    ensure!(!has_long_arc || saw_long, "FLAG_LONG_ARC set without any nibble == 15");
    Ok((tot_up, tot_dn))
}

fn decode_port_list(
    ports: &[u8],
    has_wide_ports: bool,
    wide_bytes: &[u8],
    wide_cur: &mut usize,
    out: &mut Vec<(u16, u16, bool)>,
    saw_wide: &mut bool,
) -> Result<()> {
    out.clear();
    out.reserve(ports.len());
    for &code in ports {
        let is_shortcut = (code & PORT_SHORTCUT_BIT) != 0;
        let val = code & PORT_VALUE_MASK;
        if val == PORT_WIDE_ESCAPE {
            ensure!(has_wide_ports, "wide port escape 0x7F without FLAG_WIDE_PORTS");
            *saw_wide = true;
            let a = read_u16(wide_bytes, wide_cur)?;
            let b = read_u16(wide_bytes, wide_cur)?;
            out.push((a, b, is_shortcut));
        } else {
            ensure!(val < 0x40, "invalid SWTTCH02 port code {code:#04x}");
            let a = u16::from(val >> 3);
            let b = u16::from(val & 0x07);
            out.push((a, b, is_shortcut));
        }
    }
    Ok(())
}

fn decode_compact_loops_into(bytes: &[u8], cur: &mut usize, n_loops: usize, out: &mut Vec<LoopEntry>) -> Result<()> {
    out.clear();
    out.reserve(n_loops);
    for _ in 0..n_loops {
        let pq = read_u8(bytes, cur)?;
        let (p, q) = if pq != LOOP_WIDE_ESCAPE {
            (u16::from(pq >> 4), u16::from(pq & 0x0F))
        } else {
            let p = read_u16(bytes, cur)?;
            let q = read_u16(bytes, cur)?;
            (p, q)
        };
        let w = read_f32(bytes, cur)?;
        out.push(LoopEntry { p, q, w });
    }
    Ok(())
}

// ============================================================================
// Record Encoding (Hot & Cold)
// ============================================================================

/// One pos-space shortcut or direct-stretch entry ready for `SWTTCH02` encoding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct V2Entry {
    pub(crate) a: u16,
    pub(crate) b: u16,
    pub(crate) w: f32,
    /// Witness `z_pos > x_pos`, or `NONE` for direct stretches (`WIT_DIRECT`).
    pub(crate) mid_pos: u32,
}

/// One live upward arc of vertex `x_pos`, referencing entry slices in flat buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct V2ArcRange {
    pub(crate) y_pos: u32,
    pub(crate) up_lo: usize,
    pub(crate) up_hi: usize,
    pub(crate) dn_lo: usize,
    pub(crate) dn_hi: usize,
}

/// Escape counts emitted while encoding one `SWTTCH02` record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EncodeStats {
    pub(crate) wide_ports: u64,
    pub(crate) long_arcs: u64,
}

/// Encodes one 4-byte-aligned **Hot Record** (`pos < hot_count`) into `out`.
///
/// `arcs_asc` MUST be sorted in strictly ascending `y_pos < x_pos` order with
/// every arc live (`up_hi > up_lo || dn_hi > dn_lo`).
/// `loop_wits_asc` MUST be sorted strictly ascending with every `w_pos > x_pos`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_hot_record(
    x_pos: u32,
    node_id: u32,
    deg: usize,
    parent_pos: u32,
    t_star: &[f32],
    arcs_asc: &[V2ArcRange],
    up_entries: &[V2Entry],
    dn_entries: &[V2Entry],
    loops: &[LoopEntry],
    loop_wits_asc: &[u32],
    out: &mut Vec<u8>,
) -> Result<EncodeStats> {
    let rec_start = out.len();
    let deg_u16 = u16::try_from(deg).context("junction degree exceeds u16::MAX")?;
    ensure!(t_star.len() == deg * deg, "hot t_star length mismatch");
    let live_up = arcs_asc.len();
    let live_up_u16 = u16::try_from(live_up).context("live_up exceeds u16::MAX")?;
    let n_loops = loops.len();
    let n_loops_u16 = u16::try_from(n_loops).context("n_loops exceeds u16::MAX")?;
    let n_loop_wits = if n_loops > 0 { loop_wits_asc.len() } else { 0 };
    let n_loop_wits_u16 = u16::try_from(n_loop_wits).context("n_loop_wits exceeds u16::MAX")?;

    let mut tot_up = 0usize;
    let mut tot_dn = 0usize;
    let mut has_long_arc = false;
    let mut has_wide_ports = false;
    let mut prev_y: Option<u32> = None;
    for arc in arcs_asc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        ensure!(uc + dc > 0, "empty arc passed to encode_hot_record");
        ensure!(arc.y_pos < x_pos, "hot upward arc y_pos={} >= x_pos={x_pos}", arc.y_pos);
        if let Some(py) = prev_y {
            ensure!(arc.y_pos > py, "hot arcs must be strictly ascending by y_pos");
        }
        prev_y = Some(arc.y_pos);
        if uc >= 15 || dc >= 15 {
            has_long_arc = true;
        }
        tot_up += uc;
        tot_dn += dc;
        if !has_wide_ports {
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                if e.a >= 8 || e.b >= 8 {
                    has_wide_ports = true;
                    break;
                }
            }
        }
        if !has_wide_ports {
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                if e.a >= 8 || e.b >= 8 {
                    has_wide_ports = true;
                    break;
                }
            }
        }
    }
    let tot_up_u32 = u32::try_from(tot_up).context("tot_up exceeds u32::MAX")?;
    let tot_dn_u32 = u32::try_from(tot_dn).context("tot_dn exceeds u32::MAX")?;

    let parent_in_live = parent_pos != NONE && arcs_asc.last().is_some_and(|a| a.y_pos == parent_pos);
    let parent_inline = parent_pos != NONE && !parent_in_live;
    if parent_inline {
        ensure!(parent_pos < x_pos, "inline parent_pos={parent_pos} >= x_pos={x_pos}");
    }
    let has_loops = n_loops > 0;
    let large_counts = deg >= 7 || live_up >= 255 || n_loops >= 255 || n_loop_wits >= 255 || tot_up >= 65535 || tot_dn >= 65535;

    let mut flags_deg = (deg.min(7) as u8) & DEG_MASK;
    if parent_inline {
        flags_deg |= FLAG_PARENT_INLINE;
    }
    if has_loops {
        flags_deg |= FLAG_HAS_LOOPS;
    }
    if has_long_arc {
        flags_deg |= FLAG_LONG_ARC;
    }
    if has_wide_ports {
        flags_deg |= FLAG_WIDE_PORTS;
    }
    if large_counts {
        flags_deg |= FLAG_LARGE_COUNTS;
    }

    // Header (+0..+12)
    out.extend_from_slice(&node_id.to_le_bytes());
    out.push(flags_deg);
    out.push(live_up.min(255) as u8);
    out.push(n_loops.min(255) as u8);
    out.push(n_loop_wits.min(255) as u8);
    out.extend_from_slice(&(tot_up.min(65535) as u16).to_le_bytes());
    out.extend_from_slice(&(tot_dn.min(65535) as u16).to_le_bytes());

    if parent_inline {
        out.extend_from_slice(&parent_pos.to_le_bytes());
    }
    if large_counts {
        if deg >= 7 {
            out.extend_from_slice(&deg_u16.to_le_bytes());
        }
        if live_up >= 255 {
            out.extend_from_slice(&live_up_u16.to_le_bytes());
        }
        if n_loops >= 255 {
            out.extend_from_slice(&n_loops_u16.to_le_bytes());
        }
        if n_loop_wits >= 255 {
            out.extend_from_slice(&n_loop_wits_u16.to_le_bytes());
        }
        if tot_up >= 65535 {
            out.extend_from_slice(&tot_up_u32.to_le_bytes());
        }
        if tot_dn >= 65535 {
            out.extend_from_slice(&tot_dn_u32.to_le_bytes());
        }
        pad_to_4(out, rec_start);
    }

    // CLIMB PAYLOAD (4-byte aligned relative to `rec_start`)
    out.extend_from_slice(bytemuck::cast_slice(t_star));
    for arc in arcs_asc {
        out.extend_from_slice(&arc.y_pos.to_le_bytes());
    }
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.extend_from_slice(&e.w.to_le_bytes());
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.extend_from_slice(&e.w.to_le_bytes());
        }
    }

    let mut stats = EncodeStats::default();
    for arc in arcs_asc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        out.push(((dc.min(15) as u8) << 4) | (uc.min(15) as u8));
    }
    if has_long_arc {
        for arc in arcs_asc {
            let uc = arc.up_hi - arc.up_lo;
            let dc = arc.dn_hi - arc.dn_lo;
            if uc >= 15 {
                push_long_arc_ext(out, uc);
                stats.long_arcs += 1;
            }
            if dc >= 15 {
                push_long_arc_ext(out, dc);
                stats.long_arcs += 1;
            }
        }
    }
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.push(pack_v2_port(e.a, e.b, e.mid_pos != NONE));
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.push(pack_v2_port(e.a, e.b, e.mid_pos != NONE));
        }
    }
    if has_wide_ports {
        for arc in arcs_asc {
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                if e.a >= 8 || e.b >= 8 {
                    out.extend_from_slice(&e.a.to_le_bytes());
                    out.extend_from_slice(&e.b.to_le_bytes());
                    stats.wide_ports += 1;
                }
            }
        }
        for arc in arcs_asc {
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                if e.a >= 8 || e.b >= 8 {
                    out.extend_from_slice(&e.a.to_le_bytes());
                    out.extend_from_slice(&e.b.to_le_bytes());
                    stats.wide_ports += 1;
                }
            }
        }
    }
    pad_to_4(out, rec_start);

    // UNPACK-ONLY PAYLOAD (4-byte aligned relative to `rec_start`)
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            debug_assert!(e.mid_pos == NONE || e.mid_pos > x_pos);
            out.extend_from_slice(&e.mid_pos.to_le_bytes());
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            debug_assert!(e.mid_pos == NONE || e.mid_pos > x_pos);
            out.extend_from_slice(&e.mid_pos.to_le_bytes());
        }
    }
    if has_loops {
        for &w_pos in loop_wits_asc {
            ensure!(w_pos > x_pos, "hot loop witness w_pos={w_pos} <= x_pos={x_pos}");
            out.extend_from_slice(&w_pos.to_le_bytes());
        }
        for &le in loops {
            push_compact_loop(out, le);
        }
    }
    pad_to_4(out, rec_start);
    Ok(stats)
}

/// Encodes one byte-packed **Cold Record** (`pos >= hot_count`) into `out`.
///
/// `arcs_desc` MUST be sorted in strictly descending `y_pos < x_pos` order with
/// every arc live (`up_hi > up_lo || dn_hi > dn_lo`).
/// `loop_wits_asc` MUST be sorted strictly ascending with every `w_pos > x_pos`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_cold_record(
    x_pos: u32,
    node_id: u32,
    deg: usize,
    parent_pos: u32,
    arcs_desc: &[V2ArcRange],
    up_entries: &[V2Entry],
    dn_entries: &[V2Entry],
    loops: &[LoopEntry],
    loop_wits_asc: &[u32],
    out: &mut Vec<u8>,
) -> Result<EncodeStats> {
    let deg_u16 = u16::try_from(deg).context("junction degree exceeds u16::MAX")?;
    let live_up = arcs_desc.len();
    let live_up_u16 = u16::try_from(live_up).context("live_up exceeds u16::MAX")?;
    let n_loops = loops.len();
    let n_loops_u16 = u16::try_from(n_loops).context("n_loops exceeds u16::MAX")?;
    let n_loop_wits = if n_loops > 0 { loop_wits_asc.len() } else { 0 };
    let n_loop_wits_u16 = u16::try_from(n_loop_wits).context("n_loop_wits exceeds u16::MAX")?;

    let mut has_long_arc = false;
    let mut has_wide_ports = false;
    let mut prev_y = x_pos;
    for arc in arcs_desc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        ensure!(uc + dc > 0, "empty arc passed to encode_cold_record");
        ensure!(arc.y_pos < prev_y, "cold arcs must be strictly descending < x_pos");
        prev_y = arc.y_pos;
        if uc >= 15 || dc >= 15 {
            has_long_arc = true;
        }
        if !has_wide_ports {
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                if e.a >= 8 || e.b >= 8 {
                    has_wide_ports = true;
                    break;
                }
            }
        }
        if !has_wide_ports {
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                if e.a >= 8 || e.b >= 8 {
                    has_wide_ports = true;
                    break;
                }
            }
        }
    }

    let parent_in_live = parent_pos != NONE && arcs_desc.first().is_some_and(|a| a.y_pos == parent_pos);
    let parent_inline = parent_pos != NONE && !parent_in_live;
    if parent_inline {
        ensure!(parent_pos < x_pos, "inline parent_pos={parent_pos} >= x_pos={x_pos}");
    }
    let has_loops = n_loops > 0;
    let large_counts = deg >= 7 || live_up >= 255 || (has_loops && (n_loops >= 255 || n_loop_wits >= 255));

    let mut flags_deg = (deg.min(7) as u8) & DEG_MASK;
    if parent_inline {
        flags_deg |= FLAG_PARENT_INLINE;
    }
    if has_loops {
        flags_deg |= FLAG_HAS_LOOPS;
    }
    if has_long_arc {
        flags_deg |= FLAG_LONG_ARC;
    }
    if has_wide_ports {
        flags_deg |= FLAG_WIDE_PORTS;
    }
    if large_counts {
        flags_deg |= FLAG_LARGE_COUNTS;
    }

    // Header (+0..+6 + optional fields)
    out.extend_from_slice(&node_id.to_le_bytes());
    out.push(flags_deg);
    out.push(live_up.min(255) as u8);
    if parent_inline {
        out.extend_from_slice(&parent_pos.to_le_bytes());
    }
    if has_loops {
        out.push(n_loops.min(255) as u8);
        out.push(n_loop_wits.min(255) as u8);
    }
    if large_counts {
        if deg >= 7 {
            out.extend_from_slice(&deg_u16.to_le_bytes());
        }
        if live_up >= 255 {
            out.extend_from_slice(&live_up_u16.to_le_bytes());
        }
        if has_loops && n_loops >= 255 {
            out.extend_from_slice(&n_loops_u16.to_le_bytes());
        }
        if has_loops && n_loop_wits >= 255 {
            out.extend_from_slice(&n_loop_wits_u16.to_le_bytes());
        }
    }

    // CLIMB PAYLOAD
    let mut cur = x_pos;
    for arc in arcs_desc {
        let gap = cur - arc.y_pos;
        debug_assert!(gap >= 1);
        push_uleb128(out, gap);
        cur = arc.y_pos;
    }

    let mut stats = EncodeStats::default();
    for arc in arcs_desc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        out.push(((dc.min(15) as u8) << 4) | (uc.min(15) as u8));
    }
    if has_long_arc {
        for arc in arcs_desc {
            let uc = arc.up_hi - arc.up_lo;
            let dc = arc.dn_hi - arc.dn_lo;
            if uc >= 15 {
                push_long_arc_ext(out, uc);
                stats.long_arcs += 1;
            }
            if dc >= 15 {
                push_long_arc_ext(out, dc);
                stats.long_arcs += 1;
            }
        }
    }

    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.push(pack_v2_port(e.a, e.b, e.mid_pos != NONE));
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.push(pack_v2_port(e.a, e.b, e.mid_pos != NONE));
        }
    }
    if has_wide_ports {
        for arc in arcs_desc {
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                if e.a >= 8 || e.b >= 8 {
                    out.extend_from_slice(&e.a.to_le_bytes());
                    out.extend_from_slice(&e.b.to_le_bytes());
                    stats.wide_ports += 1;
                }
            }
        }
        for arc in arcs_desc {
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                if e.a >= 8 || e.b >= 8 {
                    out.extend_from_slice(&e.a.to_le_bytes());
                    out.extend_from_slice(&e.b.to_le_bytes());
                    stats.wide_ports += 1;
                }
            }
        }
    }

    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.extend_from_slice(&e.w.to_le_bytes());
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.extend_from_slice(&e.w.to_le_bytes());
        }
    }
    if has_loops {
        for &le in loops {
            push_compact_loop(out, le);
        }
    }

    // UNPACK-ONLY PAYLOAD
    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            if e.mid_pos != NONE {
                ensure!(e.mid_pos > x_pos, "cold up witness z_pos={} <= x_pos={x_pos}", e.mid_pos);
                push_uleb128(out, e.mid_pos - x_pos);
            }
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            if e.mid_pos != NONE {
                ensure!(e.mid_pos > x_pos, "cold down witness z_pos={} <= x_pos={x_pos}", e.mid_pos);
                push_uleb128(out, e.mid_pos - x_pos);
            }
        }
    }
    if has_loops {
        for &w_pos in loop_wits_asc {
            ensure!(w_pos > x_pos, "cold loop witness w_pos={w_pos} <= x_pos={x_pos}");
            push_uleb128(out, w_pos - x_pos);
        }
    }
    Ok(stats)
}

/// Reusable per-worker scratch buffers translating Stage (b) rank-space vertex
/// results directly into encoded `SWTTCH02` records with zero per-vertex heap
/// allocations.
#[derive(Default)]
pub(crate) struct V2EncodeScratch {
    arcs: Vec<V2ArcRange>,
    up_entries: Vec<V2Entry>,
    dn_entries: Vec<V2Entry>,
    t_star_f32: Vec<f32>,
    loop_wits_pos: Vec<u32>,
    pub(crate) rec_buf: Vec<u8>,
}

/// Per-vertex direction summary returned alongside the encoded record bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VertexDirStats {
    pub(crate) empty_dirs: u64,
    pub(crate) single_dirs: u64,
    pub(crate) multi_dirs: u64,
    pub(crate) up_entries: u64,
    pub(crate) down_entries: u64,
    pub(crate) wide_ports: u64,
    pub(crate) long_arcs: u64,
    pub(crate) loop_nodes: u64,
    pub(crate) loop_entries: u64,
}

impl V2EncodeScratch {
    /// Translates rank `x`'s live arcs, witnesses, loops, and `T^*_x` into a
    /// complete `SWTTCH02` record in `self.rec_buf`, returning `(x_pos, is_hot, dir_stats)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_vertex(
        &mut self,
        x: u32,
        node_id: u32,
        deg: usize,
        parent_rank: u32,
        neighbor_ranks: &[u32],
        up_counts: &[u32],
        dn_counts: &[u32],
        up_wit: &[WitEntry],
        dn_wit: &[WitEntry],
        t_x_star_f64: &[f64],
        loops: &[LoopEntry],
        loop_wits: &[LoopExcursionWit],
        rank_to_pos: &[u32],
        hot_count: usize,
    ) -> Result<(u32, bool, VertexDirStats)> {
        let du = neighbor_ranks.len();
        debug_assert_eq!(up_counts.len(), du);
        debug_assert_eq!(dn_counts.len(), du);

        let x_pos = rank_to_pos[x as usize];
        let is_hot = (x_pos as usize) < hot_count;
        let parent_pos = if parent_rank == NONE { NONE } else { rank_to_pos[parent_rank as usize] };

        let mut stats = VertexDirStats {
            up_entries: up_wit.len() as u64,
            down_entries: dn_wit.len() as u64,
            loop_nodes: u64::from(!loops.is_empty()),
            loop_entries: loops.len() as u64,
            ..VertexDirStats::default()
        };

        self.arcs.clear();
        self.up_entries.clear();
        self.dn_entries.clear();

        let mut u_off = 0usize;
        let mut d_off = 0usize;
        for i in 0..du {
            let uc = up_counts[i] as usize;
            let dc = dn_counts[i] as usize;
            match uc {
                0 => stats.empty_dirs += 1,
                1 => stats.single_dirs += 1,
                _ => stats.multi_dirs += 1,
            }
            match dc {
                0 => stats.empty_dirs += 1,
                1 => stats.single_dirs += 1,
                _ => stats.multi_dirs += 1,
            }
            if uc > 0 || dc > 0 {
                let y_pos = rank_to_pos[neighbor_ranks[i] as usize];
                let up_lo = self.up_entries.len();
                for &e in &up_wit[u_off..u_off + uc] {
                    let mid_pos = if e.z == WIT_DIRECT { NONE } else { rank_to_pos[e.z as usize] };
                    self.up_entries.push(V2Entry {
                        a: e.a,
                        b: e.b,
                        w: e.w,
                        mid_pos,
                    });
                }
                let up_hi = self.up_entries.len();

                let dn_lo = self.dn_entries.len();
                for &e in &dn_wit[d_off..d_off + dc] {
                    let mid_pos = if e.z == WIT_DIRECT { NONE } else { rank_to_pos[e.z as usize] };
                    self.dn_entries.push(V2Entry {
                        a: e.a,
                        b: e.b,
                        w: e.w,
                        mid_pos,
                    });
                }
                let dn_hi = self.dn_entries.len();

                self.arcs.push(V2ArcRange {
                    y_pos,
                    up_lo,
                    up_hi,
                    dn_lo,
                    dn_hi,
                });
            }
            u_off += uc;
            d_off += dc;
        }
        debug_assert_eq!(u_off, up_wit.len());
        debug_assert_eq!(d_off, dn_wit.len());

        // Deduplicate & sort non-direct loop excursion witness positions ascending.
        self.loop_wits_pos.clear();
        if !loops.is_empty() {
            for &lw in loop_wits {
                if lw.z != WIT_DIRECT {
                    self.loop_wits_pos.push(rank_to_pos[lw.z as usize]);
                }
            }
            self.loop_wits_pos.sort_unstable();
            self.loop_wits_pos.dedup();
        }

        self.rec_buf.clear();
        let enc_stats = if is_hot {
            // Neighbor ranks are strictly ascending => `y_pos` is strictly descending.
            // Reverse to strictly ascending `y_pos` for binary-searchable hot records.
            self.arcs.reverse();
            self.t_star_f32.clear();
            self.t_star_f32.reserve(deg * deg);
            for &t in t_x_star_f64 {
                let f = t as f32;
                self.t_star_f32.push(if f == 0.0 { 0.0 } else { f });
            }
            encode_hot_record(
                x_pos,
                node_id,
                deg,
                parent_pos,
                &self.t_star_f32,
                &self.arcs,
                &self.up_entries,
                &self.dn_entries,
                loops,
                &self.loop_wits_pos,
                &mut self.rec_buf,
            )?
        } else {
            encode_cold_record(
                x_pos,
                node_id,
                deg,
                parent_pos,
                &self.arcs,
                &self.up_entries,
                &self.dn_entries,
                loops,
                &self.loop_wits_pos,
                &mut self.rec_buf,
            )?
        };
        stats.wide_ports = enc_stats.wide_ports;
        stats.long_arcs = enc_stats.long_arcs;
        Ok((x_pos, is_hot, stats))
    }
}

// ============================================================================
// Record Decoding (Zero-Copy Hot & Fast Cold)
// ============================================================================

/// Zero-copy view over a decoded 4-byte-aligned **Hot Record**.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(crate) struct HotRecord<'a> {
    pub(crate) node_id: u32,
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) live_up: usize,
    pub(crate) n_loops: usize,
    pub(crate) n_loop_wits: usize,
    pub(crate) tot_up: usize,
    pub(crate) tot_dn: usize,
    pub(crate) parent_pos: u32,
    pub(crate) t_star: &'a [f32],
    pub(crate) up_head_pos: &'a [u32],
    pub(crate) up_weights: &'a [f32],
    pub(crate) down_weights: &'a [f32],
    pub(crate) arc_lens: &'a [u8],
    pub(crate) arc_long_ext: &'a [u8],
    pub(crate) up_ports: &'a [u8],
    pub(crate) down_ports: &'a [u8],
    pub(crate) wide_ports: &'a [u8],
    pub(crate) up_mids: &'a [u32],
    pub(crate) down_mids: &'a [u32],
    pub(crate) loop_wits: &'a [u32],
    pub(crate) loops_bytes: &'a [u8],
    /// Byte length consumed (including trailing 4-byte alignment pad).
    pub(crate) consumed: usize,
}

impl<'a> HotRecord<'a> {
    /// Strictly parses and bounds-checks a 4-byte-aligned hot record.
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!((bytes.as_ptr() as usize & 3) == 0, "hot record slice is not 4-byte aligned");
        ensure!(bytes.len() >= 12, "truncated SWTTCH02 hot record header");

        let mut cur = 0usize;
        let node_id = read_u32(bytes, &mut cur)?;
        let flags_deg = read_u8(bytes, &mut cur)?;
        let live_up_u8 = read_u8(bytes, &mut cur)?;
        let n_loops_u8 = read_u8(bytes, &mut cur)?;
        let n_loop_wits_u8 = read_u8(bytes, &mut cur)?;
        let tot_up_u16 = read_u16(bytes, &mut cur)?;
        let tot_dn_u16 = read_u16(bytes, &mut cur)?;

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let inline_parent = if parent_inline { read_u32(bytes, &mut cur)? } else { NONE };

        let mut deg = usize::from(flags_deg & DEG_MASK);
        let mut live_up = usize::from(live_up_u8);
        let mut n_loops = usize::from(n_loops_u8);
        let mut n_loop_wits = usize::from(n_loop_wits_u8);
        let mut tot_up = usize::from(tot_up_u16);
        let mut tot_dn = usize::from(tot_dn_u16);

        if large_counts {
            let mut any_large = false;
            if deg == 7 {
                deg = usize::from(read_u16(bytes, &mut cur)?);
                ensure!(deg >= 7, "non-canonical hot deg_u16={deg} < 7");
                any_large = true;
            }
            if live_up == 255 {
                live_up = usize::from(read_u16(bytes, &mut cur)?);
                ensure!(live_up >= 255, "non-canonical hot live_up_u16={live_up} < 255");
                any_large = true;
            }
            if n_loops == 255 {
                n_loops = usize::from(read_u16(bytes, &mut cur)?);
                ensure!(n_loops >= 255, "non-canonical hot n_loops_u16={n_loops} < 255");
                any_large = true;
            }
            if n_loop_wits == 255 {
                n_loop_wits = usize::from(read_u16(bytes, &mut cur)?);
                ensure!(n_loop_wits >= 255, "non-canonical hot n_loop_wits_u16={n_loop_wits} < 255");
                any_large = true;
            }
            if tot_up == 65535 {
                tot_up = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_up >= 65535, "non-canonical hot tot_up_u32={tot_up} < 65535");
                any_large = true;
            }
            if tot_dn == 65535 {
                tot_dn = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_dn >= 65535, "non-canonical hot tot_dn_u32={tot_dn} < 65535");
                any_large = true;
            }
            ensure!(any_large, "FLAG_LARGE_COUNTS set without any overflow sentinel in hot record");
            let pad = (4 - (cur & 3)) & 3;
            let pad_slice = take_bytes(bytes, &mut cur, pad)?;
            ensure!(pad_slice.iter().all(|&b| b == 0), "non-zero padding after hot large_ext");
        } else {
            ensure!(
                deg < 7 && live_up < 255 && n_loops < 255 && n_loop_wits < 255 && tot_up < 65535 && tot_dn < 65535,
                "overflow count sentinel without FLAG_LARGE_COUNTS in hot record"
            );
        }

        if has_loops {
            ensure!(n_loops > 0, "FLAG_HAS_LOOPS set with n_loops == 0 in hot record");
        } else {
            ensure!(n_loops == 0 && n_loop_wits == 0, "loop counts non-zero without FLAG_HAS_LOOPS in hot record");
        }

        let t_star_len = deg.checked_mul(deg).context("deg * deg overflow")?;
        let t_star = take_aligned_slice::<f32>(bytes, &mut cur, t_star_len)?;
        let up_head_pos = take_aligned_slice::<u32>(bytes, &mut cur, live_up)?;
        let up_weights = take_aligned_slice::<f32>(bytes, &mut cur, tot_up)?;
        let down_weights = take_aligned_slice::<f32>(bytes, &mut cur, tot_dn)?;

        let parent_pos = if parent_inline {
            inline_parent
        } else if live_up > 0 {
            up_head_pos[live_up - 1]
        } else {
            NONE
        };

        let arc_lens = take_bytes(bytes, &mut cur, live_up)?;
        let ext_start = cur;
        if has_long_arc {
            let mut saw = false;
            for &b in arc_lens {
                if (b & 0x0F) == 15 {
                    let _ = read_long_arc_ext(bytes, &mut cur)?;
                    saw = true;
                }
                if (b >> 4) == 15 {
                    let _ = read_long_arc_ext(bytes, &mut cur)?;
                    saw = true;
                }
            }
            ensure!(saw, "FLAG_LONG_ARC set without nibble == 15 in hot record");
        }
        let arc_long_ext = &bytes[ext_start..cur];

        let up_ports = take_bytes(bytes, &mut cur, tot_up)?;
        let down_ports = take_bytes(bytes, &mut cur, tot_dn)?;

        let wide_start = cur;
        if has_wide_ports {
            let n_wide_up = up_ports.iter().filter(|&&c| (c & PORT_VALUE_MASK) == PORT_WIDE_ESCAPE).count();
            let n_wide_dn = down_ports.iter().filter(|&&c| (c & PORT_VALUE_MASK) == PORT_WIDE_ESCAPE).count();
            let n_wide = n_wide_up + n_wide_dn;
            ensure!(n_wide > 0, "FLAG_WIDE_PORTS set without wide port escape in hot record");
            let wide_byte_len = n_wide.checked_mul(4).context("wide_ports length overflow")?;
            let _ = take_bytes(bytes, &mut cur, wide_byte_len)?;
        }
        let wide_ports = &bytes[wide_start..cur];

        let mid_pad = (4 - (cur & 3)) & 3;
        let mid_pad_slice = take_bytes(bytes, &mut cur, mid_pad)?;
        ensure!(mid_pad_slice.iter().all(|&b| b == 0), "non-zero padding before hot mids");

        let up_mids = take_aligned_slice::<u32>(bytes, &mut cur, tot_up)?;
        let down_mids = take_aligned_slice::<u32>(bytes, &mut cur, tot_dn)?;
        let loop_wits = if has_loops {
            take_aligned_slice::<u32>(bytes, &mut cur, n_loop_wits)?
        } else {
            &[]
        };

        let loops_start = cur;
        if has_loops {
            for _ in 0..n_loops {
                let pq = read_u8(bytes, &mut cur)?;
                let rem = if pq == LOOP_WIDE_ESCAPE { 8 } else { 4 };
                let _ = take_bytes(bytes, &mut cur, rem)?;
            }
        }
        let loops_bytes = &bytes[loops_start..cur];

        let end_pad = (4 - (cur & 3)) & 3;
        let end_pad_slice = take_bytes(bytes, &mut cur, end_pad)?;
        ensure!(end_pad_slice.iter().all(|&b| b == 0), "non-zero trailing padding in hot record");

        Ok(Self {
            node_id,
            flags_deg,
            deg,
            live_up,
            n_loops,
            n_loop_wits,
            tot_up,
            tot_dn,
            parent_pos,
            t_star,
            up_head_pos,
            up_weights,
            down_weights,
            arc_lens,
            arc_long_ext,
            up_ports,
            down_ports,
            wide_ports,
            up_mids,
            down_mids,
            loop_wits,
            loops_bytes,
            consumed: cur,
        })
    }

    pub(crate) fn decode_arc_lens(&self, out: &mut Vec<(usize, usize)>) -> Result<(usize, usize)> {
        let mut ext_cur = 0usize;
        let (tot_up, tot_dn) = decode_arc_lens_into(self.arc_lens, (self.flags_deg & FLAG_LONG_ARC) != 0, self.arc_long_ext, &mut ext_cur, out)?;
        ensure!(ext_cur == self.arc_long_ext.len(), "trailing bytes in hot arc_long_ext");
        ensure!(
            tot_up == self.tot_up && tot_dn == self.tot_dn,
            "hot arc_lens totals ({tot_up}, {tot_dn}) != header ({}, {})",
            self.tot_up,
            self.tot_dn
        );
        Ok((tot_up, tot_dn))
    }

    pub(crate) fn decode_ports(&self, up_out: &mut Vec<(u16, u16, bool)>, dn_out: &mut Vec<(u16, u16, bool)>) -> Result<()> {
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = 0usize;
        let mut saw_wide = false;
        decode_port_list(self.up_ports, has_wide, self.wide_ports, &mut wide_cur, up_out, &mut saw_wide)?;
        decode_port_list(self.down_ports, has_wide, self.wide_ports, &mut wide_cur, dn_out, &mut saw_wide)?;
        ensure!(!has_wide || saw_wide, "FLAG_WIDE_PORTS set without wide escape");
        ensure!(wide_cur == self.wide_ports.len(), "trailing bytes in hot wide_ports");
        Ok(())
    }

    pub(crate) fn decode_loops(&self, out: &mut Vec<LoopEntry>) -> Result<()> {
        let mut cur = 0usize;
        decode_compact_loops_into(self.loops_bytes, &mut cur, self.n_loops, out)?;
        ensure!(cur == self.loops_bytes.len(), "trailing bytes in hot loops");
        Ok(())
    }
}

/// Reusable decoded buffer for a **Cold Record** (`pos >= hot_count`).
#[derive(Default, Debug)]
pub(crate) struct ColdRecordDecoded {
    pub(crate) node_id: u32,
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) parent_pos: u32,
    pub(crate) parent_inline: bool,
    pub(crate) up_head_pos: Vec<u32>,
    pub(crate) arc_lens: Vec<(usize, usize)>,
    pub(crate) up_ports: Vec<(u16, u16, bool)>,
    pub(crate) dn_ports: Vec<(u16, u16, bool)>,
    pub(crate) up_weights: Vec<f32>,
    pub(crate) dn_weights: Vec<f32>,
    pub(crate) loops: Vec<LoopEntry>,
    pub(crate) up_mids: Vec<u32>,
    pub(crate) dn_mids: Vec<u32>,
    pub(crate) loop_wits: Vec<u32>,
}

impl ColdRecordDecoded {
    pub(crate) fn bytes(&self) -> usize {
        (self.up_head_pos.capacity() + self.up_mids.capacity() + self.dn_mids.capacity() + self.loop_wits.capacity()) * 4
            + self.arc_lens.capacity() * std::mem::size_of::<(usize, usize)>()
            + (self.up_ports.capacity() + self.dn_ports.capacity()) * std::mem::size_of::<(u16, u16, bool)>()
            + (self.up_weights.capacity() + self.dn_weights.capacity()) * 4
            + self.loops.capacity() * std::mem::size_of::<LoopEntry>()
    }
}

/// Strictly decodes one byte-packed **Cold Record** at position `x_pos` into `out`,
/// returning the exact number of bytes consumed.
pub(crate) fn decode_cold_record(x_pos: u32, bytes: &[u8], out: &mut ColdRecordDecoded) -> Result<usize> {
    ensure!(bytes.len() >= 6, "truncated SWTTCH02 cold record header");
    let mut cur = 0usize;
    out.node_id = read_u32(bytes, &mut cur)?;
    let flags_deg = read_u8(bytes, &mut cur)?;
    out.flags_deg = flags_deg;
    let live_up_u8 = read_u8(bytes, &mut cur)?;

    let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
    let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
    let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
    let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
    let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;
    out.parent_inline = parent_inline;

    let inline_parent = if parent_inline { read_u32(bytes, &mut cur)? } else { NONE };
    let (mut n_loops, mut n_loop_wits) = if has_loops {
        let nl = usize::from(read_u8(bytes, &mut cur)?);
        let nlw = usize::from(read_u8(bytes, &mut cur)?);
        (nl, nlw)
    } else {
        (0usize, 0usize)
    };

    let mut deg = usize::from(flags_deg & DEG_MASK);
    let mut live_up = usize::from(live_up_u8);
    if large_counts {
        let mut any_large = false;
        if deg == 7 {
            deg = usize::from(read_u16(bytes, &mut cur)?);
            ensure!(deg >= 7, "non-canonical cold deg_u16={deg} < 7");
            any_large = true;
        }
        if live_up == 255 {
            live_up = usize::from(read_u16(bytes, &mut cur)?);
            ensure!(live_up >= 255, "non-canonical cold live_up_u16={live_up} < 255");
            any_large = true;
        }
        if has_loops && n_loops == 255 {
            n_loops = usize::from(read_u16(bytes, &mut cur)?);
            ensure!(n_loops >= 255, "non-canonical cold n_loops_u16={n_loops} < 255");
            any_large = true;
        }
        if has_loops && n_loop_wits == 255 {
            n_loop_wits = usize::from(read_u16(bytes, &mut cur)?);
            ensure!(n_loop_wits >= 255, "non-canonical cold n_loop_wits_u16={n_loop_wits} < 255");
            any_large = true;
        }
        ensure!(any_large, "FLAG_LARGE_COUNTS set without any overflow sentinel in cold record");
    } else {
        ensure!(
            deg < 7 && live_up < 255 && (!has_loops || (n_loops < 255 && n_loop_wits < 255)),
            "overflow count sentinel without FLAG_LARGE_COUNTS in cold record"
        );
    }
    if has_loops {
        ensure!(n_loops > 0, "FLAG_HAS_LOOPS set with n_loops == 0 in cold record");
    }
    out.deg = deg;

    // Decode descending `up_head_gaps` from `x_pos`.
    out.up_head_pos.clear();
    out.up_head_pos.reserve(live_up);
    let mut y_cur = x_pos;
    for _ in 0..live_up {
        let gap = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold up_head_gaps")?;
        ensure!(gap >= 1 && gap <= y_cur, "cold up_head gap {gap} out of range (cur={y_cur})");
        y_cur -= gap;
        out.up_head_pos.push(y_cur);
    }

    out.parent_pos = if parent_inline {
        ensure!(
            inline_parent == NONE || inline_parent < x_pos,
            "cold inline parent_pos={inline_parent} >= x_pos={x_pos}"
        );
        inline_parent
    } else if live_up > 0 {
        out.up_head_pos[0]
    } else {
        NONE
    };

    let arc_lens_raw = take_bytes(bytes, &mut cur, live_up)?;
    let (tot_up, tot_dn) = decode_arc_lens_into(arc_lens_raw, has_long_arc, bytes, &mut cur, &mut out.arc_lens)?;

    let up_ports_raw = take_bytes(bytes, &mut cur, tot_up)?;
    let dn_ports_raw = take_bytes(bytes, &mut cur, tot_dn)?;
    let mut saw_wide = false;
    decode_port_list(up_ports_raw, has_wide_ports, bytes, &mut cur, &mut out.up_ports, &mut saw_wide)?;
    decode_port_list(dn_ports_raw, has_wide_ports, bytes, &mut cur, &mut out.dn_ports, &mut saw_wide)?;
    ensure!(!has_wide_ports || saw_wide, "FLAG_WIDE_PORTS set without wide port escape in cold record");

    out.up_weights.clear();
    out.up_weights.reserve(tot_up);
    for _ in 0..tot_up {
        out.up_weights.push(read_f32(bytes, &mut cur)?);
    }
    out.dn_weights.clear();
    out.dn_weights.reserve(tot_dn);
    for _ in 0..tot_dn {
        out.dn_weights.push(read_f32(bytes, &mut cur)?);
    }

    out.loops.clear();
    if has_loops {
        decode_compact_loops_into(bytes, &mut cur, n_loops, &mut out.loops)?;
    }

    out.up_mids.clear();
    out.up_mids.reserve(tot_up);
    for &(_, _, is_sc) in &out.up_ports {
        if is_sc {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold up_mids_delta")?;
            ensure!(delta >= 1, "cold up witness delta must be >= 1");
            let z_pos = x_pos.checked_add(delta).context("cold up witness z_pos overflow")?;
            out.up_mids.push(z_pos);
        } else {
            out.up_mids.push(NONE);
        }
    }

    out.dn_mids.clear();
    out.dn_mids.reserve(tot_dn);
    for &(_, _, is_sc) in &out.dn_ports {
        if is_sc {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold down_mids_delta")?;
            ensure!(delta >= 1, "cold down witness delta must be >= 1");
            let z_pos = x_pos.checked_add(delta).context("cold down witness z_pos overflow")?;
            out.dn_mids.push(z_pos);
        } else {
            out.dn_mids.push(NONE);
        }
    }

    out.loop_wits.clear();
    if has_loops {
        out.loop_wits.reserve(n_loop_wits);
        for _ in 0..n_loop_wits {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold loop_wits_delta")?;
            ensure!(delta >= 1, "cold loop witness delta must be >= 1");
            let w_pos = x_pos.checked_add(delta).context("cold loop witness w_pos overflow")?;
            out.loop_wits.push(w_pos);
        }
    }

    Ok(cur)
}

// ============================================================================
// Fast Zero-Copy Hot & Cold Runtime Views (Climb & O(1) Unpack)
// ============================================================================

#[inline(always)]
fn count_wide_ports(ports: &[u8]) -> usize {
    ports.iter().filter(|&&c| (c & PORT_VALUE_MASK) == PORT_WIDE_ESCAPE).count()
}

#[inline(always)]
fn read_long_arc_ext_opt(bytes: &[u8], cur: &mut usize) -> Option<usize> {
    let b = *bytes.get(*cur)?;
    *cur += 1;
    if b < 0xFF {
        Some(usize::from(b))
    } else {
        let sl = bytes.get(*cur..cur.checked_add(4)?)?;
        *cur += 4;
        Some(u32::from_le_bytes(sl.try_into().unwrap()) as usize)
    }
}

#[inline(always)]
fn decode_one_port(code: u8, wide_ports: &[u8], wide_cur: &mut usize) -> Option<(u16, u16, bool)> {
    let is_sc = (code & PORT_SHORTCUT_BIT) != 0;
    let val = code & PORT_VALUE_MASK;
    if val != PORT_WIDE_ESCAPE {
        if val >= 0x40 {
            return None;
        }
        Some((u16::from(val >> 3), u16::from(val & 0x07), is_sc))
    } else {
        let end = wide_cur.checked_add(4)?;
        let sl = wide_ports.get(*wide_cur..end)?;
        *wide_cur = end;
        let a = u16::from_le_bytes([sl[0], sl[1]]);
        let b = u16::from_le_bytes([sl[2], sl[3]]);
        Some((a, b, is_sc))
    }
}

#[inline(always)]
fn read_f32_unaligned(bytes: &[u8], idx: usize) -> f32 {
    let off = idx * 4;
    f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

/// Scans `n_loops` compact loop entries in `loops_bytes` (sorted ascending by `(p, q)`)
/// and returns the weight of `(target_p, target_q)` if present.
#[inline]
pub(crate) fn find_compact_loop(loops_bytes: &[u8], n_loops: usize, target_p: u16, target_q: u16) -> Option<f32> {
    let mut cur = 0usize;
    let target = (target_p, target_q);
    for _ in 0..n_loops {
        let pq = *loops_bytes.get(cur)?;
        cur += 1;
        let (p, q) = if pq != LOOP_WIDE_ESCAPE {
            (u16::from(pq >> 4), u16::from(pq & 0x0F))
        } else {
            let sl = loops_bytes.get(cur..cur.checked_add(4)?)?;
            cur += 4;
            (u16::from_le_bytes([sl[0], sl[1]]), u16::from_le_bytes([sl[2], sl[3]]))
        };
        let wb = loops_bytes.get(cur..cur.checked_add(4)?)?;
        cur += 4;
        let key = (p, q);
        if key == target {
            return Some(f32::from_le_bytes(wb.try_into().unwrap()));
        }
        if key > target {
            return None;
        }
    }
    None
}

/// Unpack-only tail of a 4-byte-aligned Hot Record (`up_mids`, `down_mids`, `loop_wits`, `loops`).
#[derive(Clone, Copy)]
pub(crate) struct HotUnpackTail<'a> {
    pub(crate) wide_ports: &'a [u8],
    pub(crate) up_mids: &'a [u32],
    pub(crate) down_mids: &'a [u32],
    pub(crate) loop_wits: &'a [u32],
    pub(crate) loops_bytes: &'a [u8],
}

/// Fast zero-copy climb view over a 4-byte-aligned **Hot Record**.
///
/// Computing this view uses only header + `O(1)` offset arithmetic on the common
/// path and never dereferences unpack-only payload pages (`up_mids`, `down_mids`,
/// `loop_wits`, `loops`).
#[derive(Clone, Copy)]
pub(crate) struct HotClimbView<'a> {
    raw: &'a [u8],
    pub(crate) node_id: u32,
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) live_up: usize,
    pub(crate) n_loops: usize,
    pub(crate) n_loop_wits: usize,
    pub(crate) tot_up: usize,
    pub(crate) tot_dn: usize,
    pub(crate) parent_pos: u32,
    pub(crate) t_star: &'a [f32],
    pub(crate) up_head_pos: &'a [u32],
    pub(crate) up_weights: &'a [f32],
    pub(crate) down_weights: &'a [f32],
    pub(crate) arc_lens: &'a [u8],
    pub(crate) arc_long_ext: &'a [u8],
    pub(crate) up_ports: &'a [u8],
    pub(crate) down_ports: &'a [u8],
    after_ports_off: usize,
}

impl<'a> HotClimbView<'a> {
    #[inline]
    pub(crate) fn parse(x_pos: u32, n: u32, raw: &'a [u8]) -> Option<Self> {
        if (raw.as_ptr() as usize & 3) != 0 || raw.len() < 12 {
            return None;
        }
        let node_id = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        if node_id >= n {
            return None;
        }
        let flags_deg = raw[4];
        let live_up_u8 = raw[5];
        let n_loops_u8 = raw[6];
        let n_loop_wits_u8 = raw[7];
        let tot_up_u16 = u16::from_le_bytes([raw[8], raw[9]]);
        let tot_dn_u16 = u16::from_le_bytes([raw[10], raw[11]]);

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 12usize;
        let inline_parent = if parent_inline {
            let b = raw.get(cur..cur + 4)?;
            cur += 4;
            u32::from_le_bytes(b.try_into().unwrap())
        } else {
            NONE
        };

        let mut deg = usize::from(flags_deg & DEG_MASK);
        let mut live_up = usize::from(live_up_u8);
        let mut n_loops = usize::from(n_loops_u8);
        let mut n_loop_wits = usize::from(n_loop_wits_u8);
        let mut tot_up = usize::from(tot_up_u16);
        let mut tot_dn = usize::from(tot_dn_u16);

        if large_counts {
            if deg == 7 {
                let b = raw.get(cur..cur + 2)?;
                cur += 2;
                deg = usize::from(u16::from_le_bytes(b.try_into().unwrap()));
            }
            if live_up == 255 {
                let b = raw.get(cur..cur + 2)?;
                cur += 2;
                live_up = usize::from(u16::from_le_bytes(b.try_into().unwrap()));
            }
            if n_loops == 255 {
                let b = raw.get(cur..cur + 2)?;
                cur += 2;
                n_loops = usize::from(u16::from_le_bytes(b.try_into().unwrap()));
            }
            if n_loop_wits == 255 {
                let b = raw.get(cur..cur + 2)?;
                cur += 2;
                n_loop_wits = usize::from(u16::from_le_bytes(b.try_into().unwrap()));
            }
            if tot_up == 65535 {
                let b = raw.get(cur..cur + 4)?;
                cur += 4;
                tot_up = u32::from_le_bytes(b.try_into().unwrap()) as usize;
            }
            if tot_dn == 65535 {
                let b = raw.get(cur..cur + 4)?;
                cur += 4;
                tot_dn = u32::from_le_bytes(b.try_into().unwrap()) as usize;
            }
            cur = (cur + 3) & !3;
        }

        let t_star_len = deg.checked_mul(deg)?;
        let t_star_end = cur.checked_add(t_star_len.checked_mul(4)?)?;
        let t_star: &[f32] = if t_star_len == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..t_star_end)?).ok()?
        };
        cur = t_star_end;

        let head_end = cur.checked_add(live_up.checked_mul(4)?)?;
        let up_head_pos: &[u32] = if live_up == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..head_end)?).ok()?
        };
        cur = head_end;

        let uw_end = cur.checked_add(tot_up.checked_mul(4)?)?;
        let up_weights: &[f32] = if tot_up == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..uw_end)?).ok()?
        };
        cur = uw_end;

        let dw_end = cur.checked_add(tot_dn.checked_mul(4)?)?;
        let down_weights: &[f32] = if tot_dn == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..dw_end)?).ok()?
        };
        cur = dw_end;

        let parent_pos = if parent_inline {
            inline_parent
        } else if live_up > 0 {
            up_head_pos[live_up - 1]
        } else {
            NONE
        };
        if parent_pos != NONE && parent_pos >= x_pos {
            return None;
        }
        if live_up > 0 {
            if up_head_pos[live_up - 1] >= x_pos {
                return None;
            }
            for w in up_head_pos.windows(2) {
                if w[0] >= w[1] {
                    return None;
                }
            }
        }

        let al_end = cur.checked_add(live_up)?;
        let arc_lens = raw.get(cur..al_end)?;
        cur = al_end;

        let ext_start = cur;
        let mut sum_up = 0usize;
        let mut sum_dn = 0usize;
        if !has_long_arc {
            for &b in arc_lens {
                sum_up += usize::from(b & 0x0F);
                sum_dn += usize::from(b >> 4);
            }
        } else {
            for &b in arc_lens {
                let uc = if (b & 0x0F) == 15 {
                    read_long_arc_ext_opt(raw, &mut cur)?
                } else {
                    usize::from(b & 0x0F)
                };
                let dc = if (b >> 4) == 15 {
                    read_long_arc_ext_opt(raw, &mut cur)?
                } else {
                    usize::from(b >> 4)
                };
                sum_up = sum_up.checked_add(uc)?;
                sum_dn = sum_dn.checked_add(dc)?;
            }
        }
        if sum_up != tot_up || sum_dn != tot_dn {
            return None;
        }
        let arc_long_ext = &raw[ext_start..cur];

        let up_p_end = cur.checked_add(tot_up)?;
        let up_ports = raw.get(cur..up_p_end)?;
        cur = up_p_end;

        let dn_p_end = cur.checked_add(tot_dn)?;
        let down_ports = raw.get(cur..dn_p_end)?;
        cur = dn_p_end;

        Some(Self {
            raw,
            node_id,
            flags_deg,
            deg,
            live_up,
            n_loops,
            n_loop_wits,
            tot_up,
            tot_dn,
            parent_pos,
            t_star,
            up_head_pos,
            up_weights,
            down_weights,
            arc_lens,
            arc_long_ext,
            up_ports,
            down_ports,
            after_ports_off: cur,
        })
    }

    #[inline(always)]
    pub(crate) fn has_loops(&self) -> bool {
        (self.flags_deg & FLAG_HAS_LOOPS) != 0
    }

    #[inline(always)]
    pub(crate) fn is_fast(&self) -> bool {
        (self.flags_deg & (FLAG_LONG_ARC | FLAG_WIDE_PORTS)) == 0
    }

    /// Binary-searches `up_head_pos` (strictly ascending) for `target_pos`.
    #[inline]
    pub(crate) fn find_arc(&self, target_pos: u32) -> Option<usize> {
        self.up_head_pos.binary_search(&target_pos).ok()
    }

    /// Computes `(entry_off, entry_cnt)` for arc `arc_idx` in `up` or `down`.
    #[inline]
    pub(crate) fn arc_entry_range(&self, arc_idx: usize, upward: bool) -> Option<(usize, usize)> {
        if arc_idx >= self.live_up {
            return None;
        }
        if (self.flags_deg & FLAG_LONG_ARC) == 0 {
            let b_at = self.arc_lens[arc_idx];
            let cnt = usize::from(if upward { b_at & 0x0F } else { b_at >> 4 });
            let off = if arc_idx <= self.live_up - arc_idx {
                let mut o = 0usize;
                for &b in &self.arc_lens[..arc_idx] {
                    o += usize::from(if upward { b & 0x0F } else { b >> 4 });
                }
                o
            } else {
                let mut o = if upward { self.tot_up } else { self.tot_dn };
                for &b in &self.arc_lens[arc_idx..] {
                    o = o.checked_sub(usize::from(if upward { b & 0x0F } else { b >> 4 }))?;
                }
                o
            };
            Some((off, cnt))
        } else {
            let mut ext_cur = 0usize;
            let mut off = 0usize;
            for (k, &b) in self.arc_lens.iter().enumerate() {
                let uc = if (b & 0x0F) == 15 {
                    read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur)?
                } else {
                    usize::from(b & 0x0F)
                };
                let dc = if (b >> 4) == 15 {
                    read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur)?
                } else {
                    usize::from(b >> 4)
                };
                let c = if upward { uc } else { dc };
                if k == arc_idx {
                    return Some((off, c));
                }
                off += c;
            }
            None
        }
    }

    /// Lazily resolves the unpack-only tail (`wide_ports`, `up_mids`, `down_mids`, `loop_wits`, `loops_bytes`).
    #[inline]
    pub(crate) fn unpack_tail(&self) -> Option<HotUnpackTail<'a>> {
        let mut cur = self.after_ports_off;
        let wide_start = cur;
        if (self.flags_deg & FLAG_WIDE_PORTS) != 0 {
            let n_wide = count_wide_ports(self.up_ports) + count_wide_ports(self.down_ports);
            cur = cur.checked_add(n_wide.checked_mul(4)?)?;
            if cur > self.raw.len() {
                return None;
            }
        }
        let wide_ports = &self.raw[wide_start..cur];
        cur = (cur + 3) & !3;

        let um_end = cur.checked_add(self.tot_up.checked_mul(4)?)?;
        let up_mids: &[u32] = if self.tot_up == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(self.raw.get(cur..um_end)?).ok()?
        };
        cur = um_end;

        let dm_end = cur.checked_add(self.tot_dn.checked_mul(4)?)?;
        let down_mids: &[u32] = if self.tot_dn == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(self.raw.get(cur..dm_end)?).ok()?
        };
        cur = dm_end;

        let loop_wits: &[u32] = if self.has_loops() && self.n_loop_wits > 0 {
            let lw_end = cur.checked_add(self.n_loop_wits.checked_mul(4)?)?;
            let sl = bytemuck::try_cast_slice(self.raw.get(cur..lw_end)?).ok()?;
            cur = lw_end;
            sl
        } else {
            &[]
        };
        if cur > self.raw.len() {
            return None;
        }
        let loops_bytes = &self.raw[cur..];

        Some(HotUnpackTail {
            wide_ports,
            up_mids,
            down_mids,
            loop_wits,
            loops_bytes,
        })
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs with a
    /// monomorphized fast path when `!FLAG_LONG_ARC && !FLAG_WIDE_PORTS`.
    #[inline(always)]
    pub(crate) fn scan_arcs<const UP: bool, S, E>(
        &self,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, usize, f32) -> Result<(), E>,
    ) -> Result<(), E> {
        let (ports, weights) = if UP {
            (self.up_ports, self.up_weights)
        } else {
            (self.down_ports, self.down_weights)
        };
        if self.is_fast() {
            let mut e_idx = 0usize;
            for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
                let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                if cnt == 0 {
                    continue;
                }
                let Some(mut state) = init_arc(y_pos) else {
                    e_idx += cnt;
                    continue;
                };
                if cnt == 1 {
                    let c = ports[e_idx] & PORT_VALUE_MASK;
                    on_entry(&mut state, e_idx, usize::from(c >> 3), usize::from(c & 0x07), weights[e_idx])?;
                    e_idx += 1;
                    continue;
                }
                for i in 0..cnt {
                    let idx = e_idx + i;
                    let c = ports[idx] & PORT_VALUE_MASK;
                    on_entry(&mut state, idx, usize::from(c >> 3), usize::from(c & 0x07), weights[idx])?;
                }
                e_idx += cnt;
            }
            return Ok(());
        }

        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let wide_ports = if has_wide {
            let n_wide = count_wide_ports(self.up_ports) + count_wide_ports(self.down_ports);
            let end = self.after_ports_off + n_wide * 4;
            self.raw.get(self.after_ports_off..end).unwrap_or(&[])
        } else {
            &[]
        };
        let mut wide_cur = if has_wide && !UP { count_wide_ports(self.up_ports) * 4 } else { 0 };
        let mut ext_cur = 0usize;
        let mut e_idx = 0usize;
        for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
            let uc = if has_long && (b_len & 0x0F) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).unwrap_or(0)
            } else {
                usize::from(b_len & 0x0F)
            };
            let dc = if has_long && (b_len >> 4) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).unwrap_or(0)
            } else {
                usize::from(b_len >> 4)
            };
            let cnt = if UP { uc } else { dc };
            if cnt == 0 {
                continue;
            }
            let Some(mut state) = init_arc(y_pos) else {
                if has_wide {
                    wide_cur += count_wide_ports(&ports[e_idx..e_idx + cnt]) * 4;
                }
                e_idx += cnt;
                continue;
            };
            for i in 0..cnt {
                let idx = e_idx + i;
                let Some((a, b, _)) = decode_one_port(ports[idx], wide_ports, &mut wide_cur) else {
                    break;
                };
                on_entry(&mut state, idx, a as usize, b as usize, weights[idx])?;
            }
            e_idx += cnt;
        }
        Ok(())
    }

    /// Collects matching witness entries on `arc_idx` into `out` as `(other_port, w, mid_pos)`.
    /// When `MATCH_A == true` (downward `u -> z`), matches `a == target_port` and outputs `(b, w, mid)`.
    /// When `MATCH_A == false` (upward `z -> v`), matches `b == target_port` and outputs `(a, w, mid)`.
    #[inline]
    pub(crate) fn collect_witness_arc<const MATCH_A: bool>(
        &self,
        tail: &HotUnpackTail<'_>,
        arc_idx: usize,
        target_port: u16,
        bound_w: f64,
        out: &mut Vec<(u16, f32, u32)>,
    ) -> Option<()> {
        out.clear();
        let upward = !MATCH_A;
        let (off, cnt) = self.arc_entry_range(arc_idx, upward)?;
        let (ports, weights, mids) = if upward {
            (self.up_ports, self.up_weights, tail.up_mids)
        } else {
            (self.down_ports, self.down_weights, tail.down_mids)
        };
        if (self.flags_deg & FLAG_WIDE_PORTS) == 0 {
            if target_port < 8 {
                let target_u8 = target_port as u8;
                for idx in off..off + cnt {
                    let c = ports[idx] & PORT_VALUE_MASK;
                    let matched = if MATCH_A { (c >> 3) == target_u8 } else { (c & 0x07) == target_u8 };
                    if matched {
                        let w = weights[idx];
                        if f64::from(w) <= bound_w {
                            let other = if MATCH_A { c & 0x07 } else { c >> 3 };
                            out.push((u16::from(other), w, mids[idx]));
                        }
                    }
                }
            }
            return Some(());
        }
        let mut wide_cur = if upward {
            count_wide_ports(&self.up_ports[..off]) * 4
        } else {
            (count_wide_ports(self.up_ports) + count_wide_ports(&self.down_ports[..off])) * 4
        };
        for idx in off..off + cnt {
            let (ea, eb, _) = decode_one_port(ports[idx], tail.wide_ports, &mut wide_cur)?;
            let (matched, other) = if MATCH_A { (ea == target_port, eb) } else { (eb == target_port, ea) };
            if matched {
                let w = weights[idx];
                if f64::from(w) <= bound_w {
                    out.push((other, w, mids[idx]));
                }
            }
        }
        Some(())
    }

    /// Collects all entries `(a, b, w, mid_pos)` on `arc_idx` for loop excursion reconstruction.
    pub(crate) fn collect_arc_entries(&self, tail: &HotUnpackTail<'_>, arc_idx: usize, upward: bool, out: &mut Vec<(u16, u16, f32, u32)>) -> Option<()> {
        out.clear();
        let (off, cnt) = self.arc_entry_range(arc_idx, upward)?;
        let (ports, weights, mids) = if upward {
            (self.up_ports, self.up_weights, tail.up_mids)
        } else {
            (self.down_ports, self.down_weights, tail.down_mids)
        };
        out.reserve(cnt);
        if (self.flags_deg & FLAG_WIDE_PORTS) == 0 {
            for idx in off..off + cnt {
                let c = ports[idx] & PORT_VALUE_MASK;
                out.push((u16::from(c >> 3), u16::from(c & 0x07), weights[idx], mids[idx]));
            }
            return Some(());
        }
        let mut wide_cur = if upward {
            count_wide_ports(&self.up_ports[..off]) * 4
        } else {
            (count_wide_ports(self.up_ports) + count_wide_ports(&self.down_ports[..off])) * 4
        };
        for idx in off..off + cnt {
            let (ea, eb, _) = decode_one_port(ports[idx], tail.wide_ports, &mut wide_cur)?;
            out.push((ea, eb, weights[idx], mids[idx]));
        }
        Some(())
    }
}

/// Reusable scratch buffer for decoding Cold Record climb payloads with zero
/// per-node allocations and zero witness varint decoding.
#[derive(Default)]
pub(crate) struct ColdClimbBuf {
    up_head_pos: Vec<u32>,
    arc_lens_ext: Vec<(usize, usize)>,
    loops: Vec<LoopEntry>,
}

impl ColdClimbBuf {
    pub(crate) fn bytes(&self) -> usize {
        self.up_head_pos.capacity() * 4
            + self.arc_lens_ext.capacity() * std::mem::size_of::<(usize, usize)>()
            + self.loops.capacity() * std::mem::size_of::<LoopEntry>()
    }
}

/// Borrowed climb-only view over a decoded **Cold Record** (`pos >= hot_count`).
pub(crate) struct ColdClimbView<'a> {
    pub(crate) node_id: u32,
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) parent_pos: u32,
    pub(crate) tot_up: usize,
    pub(crate) tot_dn: usize,
    pub(crate) up_head_pos: &'a [u32],
    arc_lens_raw: &'a [u8],
    arc_lens_ext: &'a [(usize, usize)],
    pub(crate) up_ports: &'a [u8],
    pub(crate) down_ports: &'a [u8],
    wide_ports: &'a [u8],
    up_weights_bytes: &'a [u8],
    down_weights_bytes: &'a [u8],
    pub(crate) loops: &'a [LoopEntry],
}

impl<'a> ColdClimbView<'a> {
    #[inline]
    pub(crate) fn parse(x_pos: u32, n: u32, bytes: &'a [u8], buf: &'a mut ColdClimbBuf) -> Option<Self> {
        if bytes.len() < 6 {
            return None;
        }
        let node_id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if node_id >= n {
            return None;
        }
        let flags_deg = bytes[4];
        let live_up_u8 = bytes[5];

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 6usize;
        let inline_parent = if parent_inline {
            let sl = bytes.get(cur..cur + 4)?;
            cur += 4;
            u32::from_le_bytes(sl.try_into().unwrap())
        } else {
            NONE
        };
        let (mut n_loops, n_loop_wits_u8) = if has_loops {
            let nl = usize::from(*bytes.get(cur)?);
            let nlw = *bytes.get(cur + 1)?;
            cur += 2;
            (nl, nlw)
        } else {
            (0usize, 0u8)
        };
        let mut deg = usize::from(flags_deg & DEG_MASK);
        let mut live_up = usize::from(live_up_u8);
        if large_counts {
            if deg == 7 {
                let sl = bytes.get(cur..cur + 2)?;
                cur += 2;
                deg = usize::from(u16::from_le_bytes(sl.try_into().unwrap()));
            }
            if live_up == 255 {
                let sl = bytes.get(cur..cur + 2)?;
                cur += 2;
                live_up = usize::from(u16::from_le_bytes(sl.try_into().unwrap()));
            }
            if has_loops && n_loops == 255 {
                let sl = bytes.get(cur..cur + 2)?;
                cur += 2;
                n_loops = usize::from(u16::from_le_bytes(sl.try_into().unwrap()));
            }
            if has_loops && n_loop_wits_u8 == 255 {
                cur += 2;
            }
        }

        buf.up_head_pos.clear();
        let mut y_cur = x_pos;
        for _ in 0..live_up {
            let gap = decode_uleb128(bytes, &mut cur)?;
            if gap == 0 || gap > y_cur {
                return None;
            }
            y_cur -= gap;
            buf.up_head_pos.push(y_cur);
        }

        let parent_pos = if parent_inline {
            if inline_parent != NONE && inline_parent >= x_pos {
                return None;
            }
            inline_parent
        } else if live_up > 0 {
            buf.up_head_pos[0]
        } else {
            NONE
        };

        let al_end = cur.checked_add(live_up)?;
        let arc_lens_raw = bytes.get(cur..al_end)?;
        cur = al_end;

        let mut tot_up = 0usize;
        let mut tot_dn = 0usize;
        if !has_long_arc {
            for &b in arc_lens_raw {
                tot_up += usize::from(b & 0x0F);
                tot_dn += usize::from(b >> 4);
            }
        } else {
            buf.arc_lens_ext.clear();
            buf.arc_lens_ext.reserve(live_up);
            for &b in arc_lens_raw {
                let uc = if (b & 0x0F) == 15 {
                    read_long_arc_ext_opt(bytes, &mut cur)?
                } else {
                    usize::from(b & 0x0F)
                };
                let dc = if (b >> 4) == 15 {
                    read_long_arc_ext_opt(bytes, &mut cur)?
                } else {
                    usize::from(b >> 4)
                };
                tot_up = tot_up.checked_add(uc)?;
                tot_dn = tot_dn.checked_add(dc)?;
                buf.arc_lens_ext.push((uc, dc));
            }
        }

        let up_p_end = cur.checked_add(tot_up)?;
        let up_ports = bytes.get(cur..up_p_end)?;
        cur = up_p_end;

        let dn_p_end = cur.checked_add(tot_dn)?;
        let down_ports = bytes.get(cur..dn_p_end)?;
        cur = dn_p_end;

        let wide_start = cur;
        if has_wide_ports {
            let n_wide = count_wide_ports(up_ports) + count_wide_ports(down_ports);
            cur = cur.checked_add(n_wide.checked_mul(4)?)?;
            if cur > bytes.len() {
                return None;
            }
        }
        let wide_ports = &bytes[wide_start..cur];

        let uw_end = cur.checked_add(tot_up.checked_mul(4)?)?;
        let up_weights_bytes = bytes.get(cur..uw_end)?;
        cur = uw_end;

        let dw_end = cur.checked_add(tot_dn.checked_mul(4)?)?;
        let down_weights_bytes = bytes.get(cur..dw_end)?;
        cur = dw_end;

        buf.loops.clear();
        if has_loops {
            decode_compact_loops_into(bytes, &mut cur, n_loops, &mut buf.loops).ok()?;
            for &le in &buf.loops {
                if (le.p as usize) >= deg || (le.q as usize) >= deg || !le.w.is_finite() || le.w < 0.0 {
                    return None;
                }
            }
        }

        Some(Self {
            node_id,
            flags_deg,
            deg,
            parent_pos,
            tot_up,
            tot_dn,
            up_head_pos: &buf.up_head_pos,
            arc_lens_raw,
            arc_lens_ext: if has_long_arc { &buf.arc_lens_ext } else { &[] },
            up_ports,
            down_ports,
            wide_ports,
            up_weights_bytes,
            down_weights_bytes,
            loops: &buf.loops,
        })
    }

    #[inline(always)]
    pub(crate) fn is_fast(&self) -> bool {
        (self.flags_deg & (FLAG_LONG_ARC | FLAG_WIDE_PORTS)) == 0
    }

    /// Collects a `u16` bitmask of active `a` ports (`UP == true`) or `b` ports (`UP == false`).
    /// Always masks the returned bits with `full_mask` so corrupt ports never set bits `>= deg`.
    #[inline(always)]
    pub(crate) fn collect_port_mask<const UP: bool>(&self, full_mask: u16) -> u16 {
        let ports = if UP { self.up_ports } else { self.down_ports };
        let mut mask = 0u16;
        if (self.flags_deg & FLAG_WIDE_PORTS) == 0 {
            for &code in ports {
                let val = code & PORT_VALUE_MASK;
                if val >= 0x40 {
                    continue;
                }
                let port = if UP { val >> 3 } else { val & 0x07 };
                mask |= 1u16 << port;
                if (mask & full_mask) == full_mask {
                    return full_mask;
                }
            }
        } else {
            let mut wide_cur = if UP { 0 } else { count_wide_ports(self.up_ports) * 4 };
            for &code in ports {
                let Some((a, b, _)) = decode_one_port(code, self.wide_ports, &mut wide_cur) else {
                    break;
                };
                let port = if UP { a } else { b };
                if port < 16 {
                    mask |= 1u16 << port;
                    if (mask & full_mask) == full_mask {
                        return full_mask;
                    }
                }
            }
        }
        mask & full_mask
    }

    #[inline(always)]
    pub(crate) fn scan_arcs<const UP: bool, S, E>(
        &self,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, usize, f32) -> Result<(), E>,
    ) -> Result<(), E> {
        let (ports, weights_bytes) = if UP {
            (self.up_ports, self.up_weights_bytes)
        } else {
            (self.down_ports, self.down_weights_bytes)
        };
        if self.is_fast() {
            let mut e_idx = 0usize;
            for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens_raw) {
                let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                if cnt == 0 {
                    continue;
                }
                let Some(mut state) = init_arc(y_pos) else {
                    e_idx += cnt;
                    continue;
                };
                if cnt == 1 {
                    let c = ports[e_idx] & PORT_VALUE_MASK;
                    let w = read_f32_unaligned(weights_bytes, e_idx);
                    on_entry(&mut state, e_idx, usize::from(c >> 3), usize::from(c & 0x07), w)?;
                    e_idx += 1;
                    continue;
                }
                for i in 0..cnt {
                    let idx = e_idx + i;
                    let c = ports[idx] & PORT_VALUE_MASK;
                    let w = read_f32_unaligned(weights_bytes, idx);
                    on_entry(&mut state, idx, usize::from(c >> 3), usize::from(c & 0x07), w)?;
                }
                e_idx += cnt;
            }
            return Ok(());
        }

        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = if has_wide && !UP { count_wide_ports(self.up_ports) * 4 } else { 0 };
        let mut e_idx = 0usize;
        for (k, &y_pos) in self.up_head_pos.iter().enumerate() {
            let cnt = if has_long {
                let (uc, dc) = self.arc_lens_ext[k];
                if UP { uc } else { dc }
            } else {
                let b_len = self.arc_lens_raw[k];
                usize::from(if UP { b_len & 0x0F } else { b_len >> 4 })
            };
            if cnt == 0 {
                continue;
            }
            let Some(mut state) = init_arc(y_pos) else {
                if has_wide {
                    wide_cur += count_wide_ports(&ports[e_idx..e_idx + cnt]) * 4;
                }
                e_idx += cnt;
                continue;
            };
            for i in 0..cnt {
                let idx = e_idx + i;
                let Some((a, b, _)) = decode_one_port(ports[idx], self.wide_ports, &mut wide_cur) else {
                    break;
                };
                let w = read_f32_unaligned(weights_bytes, idx);
                on_entry(&mut state, idx, a as usize, b as usize, w)?;
            }
            e_idx += cnt;
        }
        Ok(())
    }
}

/// Resolves `mid_pos` (`NONE` for `WIT_DIRECT`) directly from a raw cold record
/// without allocating heap buffers.
fn resolve_cold_arc_mid(x_pos: u32, bytes: &[u8], y_pos: u32, a: u16, b: u16, expected_w: f32, upward: bool) -> Option<u32> {
    if bytes.len() < 6 {
        return None;
    }
    let flags_deg = bytes[4];
    let live_up_u8 = bytes[5];
    let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
    let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
    let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
    let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
    let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

    let mut cur = 6usize;
    if parent_inline {
        cur += 4;
    }
    let (mut n_loops, n_loop_wits_u8) = if has_loops {
        let nl = usize::from(*bytes.get(cur)?);
        let nlw = *bytes.get(cur + 1)?;
        cur += 2;
        (nl, nlw)
    } else {
        (0usize, 0u8)
    };
    let mut live_up = usize::from(live_up_u8);
    if large_counts {
        if (flags_deg & DEG_MASK) == 7 {
            cur += 2;
        }
        if live_up == 255 {
            live_up = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
            cur += 2;
        }
        if has_loops && n_loops == 255 {
            n_loops = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
            cur += 2;
        }
        if has_loops && n_loop_wits_u8 == 255 {
            cur += 2;
        }
    }

    // Locate `y_pos` in strictly descending `up_head_gaps`.
    let mut y_cur = x_pos;
    let mut found_arc = None;
    for k in 0..live_up {
        let gap = decode_uleb128(bytes, &mut cur)?;
        if gap == 0 || gap > y_cur {
            return None;
        }
        y_cur -= gap;
        if y_cur == y_pos {
            found_arc = Some(k);
        }
    }
    let target_arc = found_arc?;

    let arc_lens_raw = bytes.get(cur..cur.checked_add(live_up)?)?;
    cur += live_up;
    let mut tot_up = 0usize;
    let mut tot_dn = 0usize;
    let mut target_off = 0usize;
    let mut target_cnt = 0usize;
    for (k, &bl) in arc_lens_raw.iter().enumerate() {
        let uc = if has_long_arc && (bl & 0x0F) == 15 {
            read_long_arc_ext_opt(bytes, &mut cur)?
        } else {
            usize::from(bl & 0x0F)
        };
        let dc = if has_long_arc && (bl >> 4) == 15 {
            read_long_arc_ext_opt(bytes, &mut cur)?
        } else {
            usize::from(bl >> 4)
        };
        if k == target_arc {
            target_off = if upward { tot_up } else { tot_dn };
            target_cnt = if upward { uc } else { dc };
        }
        tot_up = tot_up.checked_add(uc)?;
        tot_dn = tot_dn.checked_add(dc)?;
    }

    let up_ports = bytes.get(cur..cur.checked_add(tot_up)?)?;
    cur += tot_up;
    let dn_ports = bytes.get(cur..cur.checked_add(tot_dn)?)?;
    cur += tot_dn;

    let wide_start = cur;
    if has_wide_ports {
        let n_wide = count_wide_ports(up_ports) + count_wide_ports(dn_ports);
        cur = cur.checked_add(n_wide.checked_mul(4)?)?;
        if cur > bytes.len() {
            return None;
        }
    }
    let wide_ports = &bytes[wide_start..cur];

    let uw_start = cur;
    cur = cur.checked_add(tot_up.checked_mul(4)?)?;
    let dw_start = cur;
    cur = cur.checked_add(tot_dn.checked_mul(4)?)?;
    if cur > bytes.len() {
        return None;
    }

    let (ports, w_bytes) = if upward {
        (up_ports, &bytes[uw_start..dw_start])
    } else {
        (dn_ports, &bytes[dw_start..cur])
    };
    let mut wide_cur = if has_wide_ports {
        let before = if upward {
            count_wide_ports(&up_ports[..target_off])
        } else {
            count_wide_ports(up_ports) + count_wide_ports(&dn_ports[..target_off])
        };
        before * 4
    } else {
        0
    };
    let expected_bits = expected_w.to_bits();
    let mut match_idx = None;
    let mut match_is_sc = false;
    for i in 0..target_cnt {
        let idx = target_off + i;
        let (ea, eb, is_sc) = decode_one_port(ports[idx], wide_ports, &mut wide_cur)?;
        if ea == a && eb == b && read_f32_unaligned(w_bytes, idx).to_bits() == expected_bits {
            match_idx = Some(idx);
            match_is_sc = is_sc;
            break;
        }
    }
    let match_idx = match_idx?;
    if !match_is_sc {
        return Some(NONE);
    }

    // Skip compact `loops` to reach `up_mids_delta` / `down_mids_delta`.
    if has_loops {
        for _ in 0..n_loops {
            let pq = *bytes.get(cur)?;
            cur += 1;
            cur = cur.checked_add(if pq == LOOP_WIDE_ESCAPE { 8 } else { 4 })?;
            if cur > bytes.len() {
                return None;
            }
        }
    }

    let skip_sc = if upward {
        up_ports[..match_idx].iter().filter(|&&c| (c & PORT_SHORTCUT_BIT) != 0).count()
    } else {
        up_ports.iter().filter(|&&c| (c & PORT_SHORTCUT_BIT) != 0).count() + dn_ports[..match_idx].iter().filter(|&&c| (c & PORT_SHORTCUT_BIT) != 0).count()
    };
    for _ in 0..skip_sc {
        decode_uleb128(bytes, &mut cur)?;
    }
    let delta = decode_uleb128(bytes, &mut cur)?;
    if delta == 0 {
        return None;
    }
    x_pos.checked_add(delta)
}

// ============================================================================
// Strict Full O(N) Verification (`load_verified` / small graphs)
// ============================================================================

/// Full `O(N)` validation of a mapped `SWTTCH02` table against `g` and `topology`.
///
/// Validates every index table, offset, alignment, record boundary, `node_id`
/// bijection (without allocating `Pool::order`), `parent_pos`, `t_star`, ports,
/// weights, shortcut witnesses, loops, and loop witnesses.
pub(crate) fn validate_v2_deep(v2: &V2Data, g: &Graph, h: &Hierarchy, path: &Path) -> Result<()> {
    let n = v2.n;
    let hot_count = v2.hot_count;

    // 1. Validate `hot_ranks` (strictly ascending, `< n`) and `hot_rank_pos`
    //    (permutation of `0..hot_count`).
    let mut prev_rank: Option<u32> = None;
    let mut seen_hot_pos = vec![false; hot_count];
    for i in 0..hot_count {
        let r = v2.hot_ranks[i];
        ensure!((r as usize) < n, "{}: hot_ranks[{i}] = {r} out of range (n={n})", path.display());
        if let Some(pr) = prev_rank {
            ensure!(pr < r, "{}: hot_ranks is not strictly ascending at index {i}", path.display());
        }
        prev_rank = Some(r);

        let p = v2.hot_rank_pos[i] as usize;
        ensure!(
            p < hot_count,
            "{}: hot_rank_pos[{i}] = {p} out of range (hot_count={hot_count})",
            path.display()
        );
        ensure!(!seen_hot_pos[p], "{}: duplicate hot_rank_pos {p}", path.display());
        seen_hot_pos[p] = true;
    }
    drop(seen_hot_pos);

    // 2. Validate `block_off` monotonicity and per-block `rec_rel` strict ordering.
    let n_blocks = n.div_ceil(V2_BLOCK_SIZE);
    let rec_total = v2.records.len() as u64;
    for b in 0..n_blocks {
        let b_start = v2.block_off[b];
        let b_end = v2.block_off[b + 1];
        ensure!(
            b_start <= b_end && b_end <= rec_total,
            "{}: invalid block_off[{b}]..[{next}] ({b_start}..{b_end}, total {rec_total})",
            path.display(),
            next = b + 1
        );
        let p_lo = b * V2_BLOCK_SIZE;
        let p_hi = (p_lo + V2_BLOCK_SIZE).min(n);
        ensure!(v2.rec_rel[p_lo] == 0, "{}: rec_rel[{p_lo}] != 0 at block start", path.display());
        let span = b_end - b_start;
        for p in p_lo..p_hi {
            let rel = u64::from(v2.rec_rel[p]);
            ensure!(rel < span, "{}: rec_rel[{p}] = {rel} >= block span {span}", path.display());
            if p + 1 < p_hi {
                let next_rel = u64::from(v2.rec_rel[p + 1]);
                ensure!(
                    rel < next_rel,
                    "{}: rec_rel not strictly increasing at pos {p} ({rel} >= {next_rel})",
                    path.display()
                );
            }
        }
    }

    // 3. Validate every record `pos in 0..n` in ascending `pos` order.
    //    Because every upward arc satisfies `y_pos < pos`, `degs[y_pos]` is
    //    always already populated when validating record `pos`.
    let mut degs = vec![0u16; n];
    let mut hot_arc_lens = Vec::new();
    let mut hot_up_ports = Vec::new();
    let mut hot_dn_ports = Vec::new();
    let mut hot_loops = Vec::new();
    let mut cold = ColdRecordDecoded::default();

    for pos in 0..n {
        let pos_u32 = pos as u32;
        let (start, end) = v2.record_range(pos_u32);
        ensure!(
            start < end && end <= v2.records.len(),
            "{}: invalid record range [{start}..{end}) at pos {pos}",
            path.display()
        );
        let slice = &v2.records[start..end];

        if pos < hot_count {
            ensure!((start & 3) == 0, "{}: hot record pos {pos} offset {start} not 4-byte aligned", path.display());
            ensure!(
                end <= v2.hot_bytes,
                "{}: hot record pos {pos} end {end} > hot_bytes {}",
                path.display(),
                v2.hot_bytes
            );
            let rec = HotRecord::parse(slice).with_context(|| format!("{}: hot record pos {pos}", path.display()))?;
            if pos + 1 < hot_count {
                ensure!(
                    start + rec.consumed == end,
                    "{}: hot record pos {pos} consumed {} != slice len {}",
                    path.display(),
                    rec.consumed,
                    end - start
                );
            } else {
                ensure!(
                    start + rec.consumed == v2.hot_raw_bytes && end == v2.hot_bytes,
                    "{}: final hot record pos {pos} end mismatch (consumed_end={}, hot_raw_bytes={}, end={}, hot_bytes={})",
                    path.display(),
                    start + rec.consumed,
                    v2.hot_raw_bytes,
                    end,
                    v2.hot_bytes
                );
                ensure!(
                    v2.records[v2.hot_raw_bytes..v2.hot_bytes].iter().all(|&b| b == 0),
                    "{}: non-zero padding between hot_raw_bytes and hot_bytes",
                    path.display()
                );
            }

            let deg_x = validate_common_node(v2, g, h, pos_u32, rec.node_id, rec.deg, rec.parent_pos, path)?;
            degs[pos] = u16::try_from(deg_x).context("graph junction degree exceeds u16::MAX")?;

            // Validate `parent_inline` consistency and strict ascending `up_head_pos`.
            let parent_inline = (rec.flags_deg & FLAG_PARENT_INLINE) != 0;
            if parent_inline {
                ensure!(
                    rec.parent_pos != NONE && rec.parent_pos < pos_u32,
                    "{}: invalid inline parent_pos {} at hot pos {pos}",
                    path.display(),
                    rec.parent_pos
                );
                ensure!(
                    !rec.up_head_pos.contains(&rec.parent_pos),
                    "{}: inline parent_pos {} also present in hot up_head_pos at pos {pos}",
                    path.display(),
                    rec.parent_pos
                );
            }
            for (k, &y_pos) in rec.up_head_pos.iter().enumerate() {
                ensure!(y_pos < pos_u32, "{}: hot up_head_pos[{k}]={y_pos} >= pos {pos}", path.display());
                if k > 0 {
                    ensure!(
                        rec.up_head_pos[k - 1] < y_pos,
                        "{}: hot up_head_pos not strictly ascending at pos {pos}",
                        path.display()
                    );
                }
            }

            // Validate `t_star` values (finite >= 0.0 or +INF; never NaN or negative).
            for (ti, &t) in rec.t_star.iter().enumerate() {
                ensure!(
                    !t.is_nan() && (t == f32::INFINITY || (t.is_finite() && t >= 0.0)),
                    "{}: invalid hot t_star[{ti}] = {t} at pos {pos}",
                    path.display()
                );
            }

            rec.decode_arc_lens(&mut hot_arc_lens)
                .with_context(|| format!("{}: hot arc_lens at pos {pos}", path.display()))?;
            rec.decode_ports(&mut hot_up_ports, &mut hot_dn_ports)
                .with_context(|| format!("{}: hot ports at pos {pos}", path.display()))?;
            rec.decode_loops(&mut hot_loops)
                .with_context(|| format!("{}: hot loops at pos {pos}", path.display()))?;

            validate_entries(
                pos_u32,
                n,
                deg_x,
                &degs,
                rec.up_head_pos,
                &hot_arc_lens,
                &hot_up_ports,
                &hot_dn_ports,
                rec.up_weights,
                rec.down_weights,
                rec.up_mids,
                rec.down_mids,
                path,
            )?;
            validate_loops_and_wits(pos_u32, n, deg_x, &hot_loops, rec.loop_wits, path)?;
        } else {
            ensure!(
                start >= v2.hot_bytes,
                "{}: cold record pos {pos} start {start} < hot_bytes {}",
                path.display(),
                v2.hot_bytes
            );
            let consumed = decode_cold_record(pos_u32, slice, &mut cold).with_context(|| format!("{}: cold record pos {pos}", path.display()))?;
            ensure!(
                consumed == slice.len(),
                "{}: cold record pos {pos} consumed {consumed} != slice len {}",
                path.display(),
                slice.len()
            );

            let deg_x = validate_common_node(v2, g, h, pos_u32, cold.node_id, cold.deg, cold.parent_pos, path)?;
            degs[pos] = u16::try_from(deg_x).context("graph junction degree exceeds u16::MAX")?;

            if cold.parent_inline {
                ensure!(
                    cold.parent_pos != NONE && cold.parent_pos < pos_u32,
                    "{}: invalid inline parent_pos {} at cold pos {pos}",
                    path.display(),
                    cold.parent_pos
                );
                ensure!(
                    !cold.up_head_pos.contains(&cold.parent_pos),
                    "{}: inline parent_pos {} also present in cold up_head_pos at pos {pos}",
                    path.display(),
                    cold.parent_pos
                );
            }

            validate_entries(
                pos_u32,
                n,
                deg_x,
                &degs,
                &cold.up_head_pos,
                &cold.arc_lens,
                &cold.up_ports,
                &cold.dn_ports,
                &cold.up_weights,
                &cold.dn_weights,
                &cold.up_mids,
                &cold.dn_mids,
                path,
            )?;
            validate_loops_and_wits(pos_u32, n, deg_x, &cold.loops, &cold.loop_wits, path)?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_common_node(v2: &V2Data, g: &Graph, h: &Hierarchy, pos: u32, node_id: u32, rec_deg: usize, rec_parent_pos: u32, path: &Path) -> Result<usize> {
    let n = v2.n;
    ensure!(
        (node_id as usize) < g.n_nodes(),
        "{}: node_id {node_id} out of range at pos {pos}",
        path.display()
    );
    let r = h.rank[node_id as usize];
    ensure!((r as usize) < n, "{}: topology rank {r} out of range for node {node_id}", path.display());
    let expected_pos = v2.rank_to_pos(r);
    ensure!(
        expected_pos == pos,
        "{}: node_id {node_id} (rank {r}) mapped to pos {expected_pos}, expected {pos}",
        path.display()
    );
    let deg_x = g.out_arcs(node_id).len();
    ensure!(
        rec_deg == deg_x,
        "{}: degree mismatch at pos {pos} (record {rec_deg} != graph {deg_x})",
        path.display()
    );
    let par_r = h.parent[r as usize];
    let expected_par_pos = if par_r == NONE {
        NONE
    } else {
        ensure!(
            (par_r as usize) < n,
            "{}: topology parent rank {par_r} out of range at rank {r}",
            path.display()
        );
        v2.rank_to_pos(par_r)
    };
    ensure!(
        rec_parent_pos == expected_par_pos,
        "{}: parent_pos mismatch at pos {pos} (record {rec_parent_pos} != expected {expected_par_pos})",
        path.display()
    );
    Ok(deg_x)
}

#[allow(clippy::too_many_arguments)]
fn validate_entries(
    pos: u32,
    n: usize,
    deg_x: usize,
    degs: &[u16],
    up_head_pos: &[u32],
    arc_lens: &[(usize, usize)],
    up_ports: &[(u16, u16, bool)],
    dn_ports: &[(u16, u16, bool)],
    up_weights: &[f32],
    dn_weights: &[f32],
    up_mids: &[u32],
    dn_mids: &[u32],
    path: &Path,
) -> Result<()> {
    let mut u_off = 0usize;
    let mut d_off = 0usize;
    for (&y_pos, &(uc, dc)) in up_head_pos.iter().zip(arc_lens) {
        ensure!(uc + dc > 0, "{}: empty arc at pos {pos} -> {y_pos}", path.display());
        let deg_y = usize::from(degs[y_pos as usize]);
        for i in u_off..u_off + uc {
            let (a, b, is_sc) = up_ports[i];
            ensure!(
                (a as usize) < deg_x && (b as usize) < deg_y,
                "{}: up port ({a}, {b}) out of bounds ({deg_x}, {deg_y}) at pos {pos}",
                path.display()
            );
            let w = up_weights[i];
            ensure!(w.is_finite() && w >= 0.0, "{}: invalid up weight {w} at pos {pos}", path.display());
            let mid = up_mids[i];
            ensure!(
                is_sc == (mid != NONE),
                "{}: up is_shortcut flag ({is_sc}) mismatches mid ({mid}) at pos {pos}",
                path.display()
            );
            if mid != NONE {
                ensure!(mid > pos && (mid as usize) < n, "{}: up mid {mid} out of range at pos {pos}", path.display());
            }
        }
        u_off += uc;

        for i in d_off..d_off + dc {
            let (a, b, is_sc) = dn_ports[i];
            ensure!(
                (a as usize) < deg_y && (b as usize) < deg_x,
                "{}: down port ({a}, {b}) out of bounds ({deg_y}, {deg_x}) at pos {pos}",
                path.display()
            );
            let w = dn_weights[i];
            ensure!(w.is_finite() && w >= 0.0, "{}: invalid down weight {w} at pos {pos}", path.display());
            let mid = dn_mids[i];
            ensure!(
                is_sc == (mid != NONE),
                "{}: down is_shortcut flag ({is_sc}) mismatches mid ({mid}) at pos {pos}",
                path.display()
            );
            if mid != NONE {
                ensure!(mid > pos && (mid as usize) < n, "{}: down mid {mid} out of range at pos {pos}", path.display());
            }
        }
        d_off += dc;
    }
    ensure!(
        u_off == up_ports.len() && d_off == dn_ports.len(),
        "{}: entry sum mismatch at pos {pos}",
        path.display()
    );
    Ok(())
}

fn validate_loops_and_wits(pos: u32, n: usize, deg_x: usize, loops: &[LoopEntry], loop_wits: &[u32], path: &Path) -> Result<()> {
    let mut prev_pq: Option<(u16, u16)> = None;
    for &le in loops {
        ensure!(
            (le.p as usize) < deg_x && (le.q as usize) < deg_x,
            "{}: loop entry ports ({}, {}) out of bounds ({deg_x}) at pos {pos}",
            path.display(),
            le.p,
            le.q
        );
        ensure!(
            le.w.is_finite() && le.w >= 0.0,
            "{}: invalid loop entry weight {} at pos {pos}",
            path.display(),
            le.w
        );
        if let Some(prev) = prev_pq {
            ensure!(prev < (le.p, le.q), "{}: loops not strictly ascending at pos {pos}", path.display());
        }
        prev_pq = Some((le.p, le.q));
    }
    let mut prev_w: Option<u32> = None;
    for &w_pos in loop_wits {
        ensure!(
            w_pos > pos && (w_pos as usize) < n,
            "{}: loop witness w_pos={w_pos} out of range at pos {pos}",
            path.display()
        );
        if let Some(pw) = prev_w {
            ensure!(pw < w_pos, "{}: loop_wits not strictly ascending at pos {pos}", path.display());
        }
        prev_w = Some(w_pos);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order};
    use crate::test_support::Network;

    /// Allocates a 4-byte-aligned byte copy of `raw` via `Vec<u32>` so HotRecord
    /// tests never depend on allocator alignment for tiny slices.
    fn aligned_copy(raw: &[u8]) -> Vec<u32> {
        let words = raw.len().div_ceil(4);
        let mut out = vec![0u32; words];
        bytemuck::cast_slice_mut::<u32, u8>(&mut out)[..raw.len()].copy_from_slice(raw);
        out
    }

    fn verify_layout_invariants(h: &Hierarchy, hot_min: u32) {
        let layout = compute_v2_layout(h, hot_min);
        let n = h.n_states();
        assert_eq!(layout.rank_to_pos.len(), n);
        assert_eq!(layout.hot_ranks.len(), layout.hot_count);
        assert_eq!(layout.hot_rank_pos.len(), layout.hot_count);

        // Bijection + exact closed-form `rank_to_pos_lookup` agreement across ALL ranks.
        let mut seen = vec![false; n];
        for r in 0..n as u32 {
            let pos = layout.rank_to_pos[r as usize];
            assert!((pos as usize) < n);
            assert!(!seen[pos as usize], "duplicate pos {pos}");
            seen[pos as usize] = true;
            let formula = rank_to_pos_lookup(n, &layout.hot_ranks, &layout.hot_rank_pos, r);
            assert_eq!(formula, pos, "rank_to_pos_lookup mismatch at rank {r} (hot_min={hot_min})");
        }

        // Theorem 1: pos[y] < pos[x] strictly on every upward arc, upward-closed hot prefix,
        // and parent_pos == max(pos[y]) over all upward arcs of x.
        for x in 0..n as u32 {
            let px = layout.rank_to_pos[x as usize];
            let ups = h.up(x);
            let mut max_y_pos = 0u32;
            for &y in ups {
                let py = layout.rank_to_pos[y as usize];
                assert!(py < px, "topo violation: x={x}(pos {px}) -> y={y}(pos {py})");
                if (px as usize) < layout.hot_count {
                    assert!((py as usize) < layout.hot_count, "hot prefix not upward-closed");
                }
                max_y_pos = max_y_pos.max(py);
            }
            let par = h.parent[x as usize];
            if par == NONE {
                assert!(ups.is_empty());
            } else {
                let ppar = layout.rank_to_pos[par as usize];
                assert_eq!(ppar, max_y_pos, "parent_pos != max(up_head_pos) at rank {x}");
            }
        }
    }

    #[test]
    fn compute_v2_layout_invariants_across_grid_random_disconnected_and_comb_graphs() {
        // 1. Grid graph (10x10).
        let side = 10u32;
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| [-900_000_000 + (i % side) as i32 * 2000, 380_000_000 + (i / side) as i32 * 2000])
            .collect();
        let mut net = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = y * side + x;
                if x + 1 < side {
                    net.edge(a, a + 1);
                }
                if y + 1 < side {
                    net.edge(a, a + side);
                }
            }
        }
        let g_grid = net.build();
        let j_grid = Junctions::of(&g_grid);
        let ord_grid = junction_order(&j_grid, &OrderParams { leaf: 4, ..Default::default() });
        let h_grid = junction_hierarchy(&j_grid, &ord_grid).unwrap();
        for hm in [1, 2, 4, 8, 16, 64, 512] {
            verify_layout_invariants(&h_grid, hm);
        }

        // 2. Disconnected multi-component graph (including isolated degree-0 nodes & comb spine).
        let mut dnodes = Vec::new();
        for i in 0..70u32 {
            dnodes.push([-900_000_000 + i as i32 * 1000, 380_000_000 + (i % 3) as i32 * 500]);
        }
        let mut dnet = Network::new(&dnodes);
        // Component A: long comb (spine 0..25 with pendant teeth 25..50).
        for i in 0..24u32 {
            dnet.edge(i, i + 1);
        }
        for i in 0..25u32 {
            dnet.edge(i, 25 + i);
        }
        // Component B: small cycle 50..58 with random chords.
        for i in 50..57u32 {
            dnet.edge(i, i + 1);
        }
        dnet.edge(57, 50);
        dnet.edge(50, 54);
        dnet.edge(52, 56);
        // Component C: pair 60-61. Nodes 62..70 are disconnected/isolated after build.
        dnet.edge(60, 61);
        let g_disc = dnet.build();
        let j_disc = Junctions::of(&g_disc);
        let ord_disc = junction_order(&j_disc, &OrderParams { leaf: 3, ..Default::default() });
        let h_disc = junction_hierarchy(&j_disc, &ord_disc).unwrap();
        for hm in [1, 3, 10, 50, 512] {
            verify_layout_invariants(&h_disc, hm);
        }

        // 3. Random sparse graph.
        let mut seed = 0x9e37_79b9u32;
        let mut next = |m: u32| -> u32 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % m
        };
        let rnodes: Vec<[i32; 2]> = (0..80u32).map(|i| [-900_000_000 + next(50_000) as i32, 380_000_000 + i as i32 * 500]).collect();
        let mut rnet = Network::new(&rnodes);
        for i in 0..79u32 {
            rnet.edge(i, i + 1);
        }
        for _ in 0..160 {
            let a = next(80);
            let b = next(80);
            if a != b {
                rnet.edge(a, b);
            }
        }
        let g_rand = rnet.build();
        let j_rand = Junctions::of(&g_rand);
        let ord_rand = junction_order(&j_rand, &OrderParams { leaf: 4, ..Default::default() });
        let h_rand = junction_hierarchy(&j_rand, &ord_rand).unwrap();
        for hm in [1, 4, 16, 128] {
            verify_layout_invariants(&h_rand, hm);
        }
    }

    #[test]
    fn uleb128_roundtrip_and_rejects_malformed() {
        for v in [0u32, 1, 127, 128, 255, 16_383, 16_384, (1 << 21) - 1, 1 << 21, (1 << 28) - 1, 1 << 28, u32::MAX] {
            let mut buf = Vec::new();
            push_uleb128(&mut buf, v);
            let mut cur = 0;
            assert_eq!(decode_uleb128(&buf, &mut cur), Some(v));
            assert_eq!(cur, buf.len());
        }
        // Truncated varint.
        assert_eq!(decode_uleb128(&[0x80], &mut 0), None);
        // Overflow past 32 bits (5th byte >= 0x10).
        assert_eq!(decode_uleb128(&[0xFF, 0xFF, 0xFF, 0xFF, 0x10], &mut 0), None);
        // Overlong zero-padded varint.
        assert_eq!(decode_uleb128(&[0x81, 0x00], &mut 0), None);
    }

    #[allow(clippy::too_many_arguments)]
    fn roundtrip_hot_and_cold(
        x_pos: u32,
        node_id: u32,
        deg: usize,
        parent_pos: u32,
        arcs_asc: &[V2ArcRange],
        up_entries: &[V2Entry],
        dn_entries: &[V2Entry],
        loops: &[LoopEntry],
        loop_wits_asc: &[u32],
    ) {
        let t_star: Vec<f32> = (0..deg * deg).map(|i| if i % 5 == 0 { f32::INFINITY } else { (i as f32) * 0.25 }).collect();

        // --- Hot round-trip ---
        let mut hot_raw = Vec::new();
        encode_hot_record(
            x_pos,
            node_id,
            deg,
            parent_pos,
            &t_star,
            arcs_asc,
            up_entries,
            dn_entries,
            loops,
            loop_wits_asc,
            &mut hot_raw,
        )
        .unwrap();
        assert_eq!(hot_raw.len() % 4, 0);
        let words = aligned_copy(&hot_raw);
        let aligned_bytes = &bytemuck::cast_slice::<u32, u8>(&words)[..hot_raw.len()];
        let hrec = HotRecord::parse(aligned_bytes).unwrap();
        assert_eq!(hrec.consumed, hot_raw.len());
        assert_eq!(hrec.node_id, node_id);
        assert_eq!(hrec.deg, deg);
        assert_eq!(hrec.parent_pos, parent_pos);
        assert_eq!(hrec.t_star, t_star.as_slice());
        assert_eq!(hrec.up_head_pos.len(), arcs_asc.len());
        for (k, arc) in arcs_asc.iter().enumerate() {
            assert_eq!(hrec.up_head_pos[k], arc.y_pos);
        }
        let mut dec_lens = Vec::new();
        hrec.decode_arc_lens(&mut dec_lens).unwrap();
        let mut dec_up = Vec::new();
        let mut dec_dn = Vec::new();
        hrec.decode_ports(&mut dec_up, &mut dec_dn).unwrap();
        let mut dec_loops = Vec::new();
        hrec.decode_loops(&mut dec_loops).unwrap();
        assert_eq!(dec_loops, loops);
        assert_eq!(hrec.loop_wits, if loops.is_empty() { &[][..] } else { loop_wits_asc });

        let mut u_i = 0usize;
        let mut d_i = 0usize;
        for (k, arc) in arcs_asc.iter().enumerate() {
            assert_eq!(dec_lens[k], (arc.up_hi - arc.up_lo, arc.dn_hi - arc.dn_lo));
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                assert_eq!(dec_up[u_i], (e.a, e.b, e.mid_pos != NONE));
                assert_eq!(hrec.up_weights[u_i].to_bits(), e.w.to_bits());
                assert_eq!(hrec.up_mids[u_i], e.mid_pos);
                u_i += 1;
            }
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                assert_eq!(dec_dn[d_i], (e.a, e.b, e.mid_pos != NONE));
                assert_eq!(hrec.down_weights[d_i].to_bits(), e.w.to_bits());
                assert_eq!(hrec.down_mids[d_i], e.mid_pos);
                d_i += 1;
            }
        }

        // --- Cold round-trip (reverse arcs to descending `y_pos`) ---
        let mut arcs_desc = arcs_asc.to_vec();
        arcs_desc.reverse();
        let mut cold_raw = Vec::new();
        encode_cold_record(
            x_pos,
            node_id,
            deg,
            parent_pos,
            &arcs_desc,
            up_entries,
            dn_entries,
            loops,
            loop_wits_asc,
            &mut cold_raw,
        )
        .unwrap();
        let mut crec = ColdRecordDecoded::default();
        let consumed = decode_cold_record(x_pos, &cold_raw, &mut crec).unwrap();
        assert_eq!(consumed, cold_raw.len());
        assert_eq!(crec.node_id, node_id);
        assert_eq!(crec.deg, deg);
        assert_eq!(crec.parent_pos, parent_pos);
        assert_eq!(crec.loops, loops);
        assert_eq!(crec.loop_wits, if loops.is_empty() { &[][..] } else { loop_wits_asc });

        let mut u_i = 0usize;
        let mut d_i = 0usize;
        for (k, arc) in arcs_desc.iter().enumerate() {
            assert_eq!(crec.up_head_pos[k], arc.y_pos);
            assert_eq!(crec.arc_lens[k], (arc.up_hi - arc.up_lo, arc.dn_hi - arc.dn_lo));
            for e in &up_entries[arc.up_lo..arc.up_hi] {
                assert_eq!(crec.up_ports[u_i], (e.a, e.b, e.mid_pos != NONE));
                assert_eq!(crec.up_weights[u_i].to_bits(), e.w.to_bits());
                assert_eq!(crec.up_mids[u_i], e.mid_pos);
                u_i += 1;
            }
            for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
                assert_eq!(crec.dn_ports[d_i], (e.a, e.b, e.mid_pos != NONE));
                assert_eq!(crec.dn_weights[d_i].to_bits(), e.w.to_bits());
                assert_eq!(crec.dn_mids[d_i], e.mid_pos);
                d_i += 1;
            }
        }
    }

    #[test]
    fn hot_and_cold_codec_roundtrips_all_flags_and_overflows() {
        // 1. Deg == 0, du == 0 (root / isolated node).
        roundtrip_hot_and_cold(0, 42, 0, NONE, &[], &[], &[], &[], &[]);

        // 2. Normal node with parent in live_up, mix of WIT_DIRECT and shortcuts, loops + loop_wits.
        let up = vec![
            V2Entry {
                a: 0,
                b: 1,
                w: 12.5,
                mid_pos: NONE,
            },
            V2Entry {
                a: 2,
                b: 3,
                w: 33.25,
                mid_pos: 105,
            },
            V2Entry {
                a: 1,
                b: 0,
                w: 7.0,
                mid_pos: 500,
            },
        ];
        let dn = vec![
            V2Entry {
                a: 1,
                b: 0,
                w: 13.0,
                mid_pos: NONE,
            },
            V2Entry {
                a: 0,
                b: 2,
                w: 40.0,
                mid_pos: 250,
            },
        ];
        let arcs = vec![
            V2ArcRange {
                y_pos: 10,
                up_lo: 0,
                up_hi: 2,
                dn_lo: 0,
                dn_hi: 1,
            },
            V2ArcRange {
                y_pos: 95,
                up_lo: 2,
                up_hi: 3,
                dn_lo: 1,
                dn_hi: 2,
            },
        ];
        let loops = vec![LoopEntry { p: 0, q: 1, w: 4.5 }, LoopEntry { p: 2, q: 3, w: 9.0 }];
        let lw = vec![101, 150, 999];
        roundtrip_hot_and_cold(100, 777, 4, 95, &arcs, &up, &dn, &loops, &lw);

        // 3. Inline parent (`FLAG_PARENT_INLINE` with `du == 0` AND with `live_up > 0`).
        roundtrip_hot_and_cold(100, 778, 3, 98, &[], &[], &[], &[], &[]);
        roundtrip_hot_and_cold(100, 779, 4, 98, &arcs, &up, &dn, &[], &[]);

        // 4. Loops with 0 loop_wits (direct self-loop only) + wide loop entry (`p == 15, q == 15` and `p >= 16`).
        let wide_loops = vec![
            LoopEntry { p: 0, q: 15, w: 1.0 },
            LoopEntry { p: 15, q: 15, w: 2.0 },
            LoopEntry { p: 16, q: 19, w: 3.5 },
        ];
        roundtrip_hot_and_cold(100, 800, 20, NONE, &[], &[], &[], &wide_loops, &[]);

        // 5. WIDE_PORT (`deg >= 16`), LONG_ARC (`14, 15, 254, 255, 300` entries),
        //    and LARGE_COUNTS (`live_up >= 255`, `n_loops >= 255`, `n_loop_wits >= 255`).
        let mut big_up = Vec::new();
        let mut big_dn = Vec::new();
        let mut big_arcs = Vec::new();
        let x_pos = 10_000u32;
        let test_counts = [0usize, 14, 15, 254, 255, 300];
        for k in 0..260usize {
            let y_pos = 100 + (k as u32) * 3;
            let uc = if k < test_counts.len() { test_counts[k] } else { 1 };
            let dc = if k < test_counts.len() { test_counts[test_counts.len() - 1 - k] } else { 0 };
            let up_lo = big_up.len();
            for j in 0..uc {
                big_up.push(V2Entry {
                    a: (j % 20) as u16,
                    b: ((j + 7) % 20) as u16,
                    w: (j as f32) * 0.5 + 1.0,
                    mid_pos: if j % 3 == 0 { NONE } else { x_pos + 1 + (j as u32) },
                });
            }
            let up_hi = big_up.len();
            let dn_lo = big_dn.len();
            for j in 0..dc {
                big_dn.push(V2Entry {
                    a: ((j + 9) % 20) as u16,
                    b: (j % 20) as u16,
                    w: (j as f32) * 0.25 + 2.0,
                    mid_pos: if j % 2 == 0 { NONE } else { x_pos + 50 + (j as u32) },
                });
            }
            let dn_hi = big_dn.len();
            big_arcs.push(V2ArcRange {
                y_pos,
                up_lo,
                up_hi,
                dn_lo,
                dn_hi,
            });
        }
        let mut big_loops = Vec::new();
        for p in 0..20u16 {
            for q in 0..15u16 {
                big_loops.push(LoopEntry {
                    p,
                    q,
                    w: (p as f32) + (q as f32) * 0.1,
                });
            }
        }
        assert!(big_loops.len() >= 255);
        let big_lw: Vec<u32> = (0..260u32).map(|i| x_pos + 1 + i * 2).collect();
        roundtrip_hot_and_cold(x_pos, 999, 20, big_arcs.last().unwrap().y_pos, &big_arcs, &big_up, &big_dn, &big_loops, &big_lw);
    }

    #[test]
    fn decoders_reject_truncated_and_corrupt_records_without_panicking() {
        let up = vec![V2Entry {
            a: 0,
            b: 1,
            w: 5.0,
            mid_pos: 200,
        }];
        let arcs_asc = vec![V2ArcRange {
            y_pos: 10,
            up_lo: 0,
            up_hi: 1,
            dn_lo: 0,
            dn_hi: 0,
        }];
        let loops = vec![LoopEntry { p: 0, q: 1, w: 2.0 }];
        let lw = vec![201];
        let t_star = vec![0.0f32; 4];

        let mut hot = Vec::new();
        encode_hot_record(100, 1, 2, 10, &t_star, &arcs_asc, &up, &[], &loops, &lw, &mut hot).unwrap();
        // Every proper prefix of a hot record must return Err (zero panics).
        for len in 0..hot.len() {
            let words = aligned_copy(&hot[..len]);
            let sl = &bytemuck::cast_slice::<u32, u8>(&words)[..len];
            assert!(HotRecord::parse(sl).is_err(), "hot prefix len {len} should fail");
        }

        let mut cold = Vec::new();
        encode_cold_record(100, 1, 2, 10, &arcs_asc, &up, &[], &loops, &lw, &mut cold).unwrap();
        let mut crec = ColdRecordDecoded::default();
        for len in 0..cold.len() {
            assert!(decode_cold_record(100, &cold[..len], &mut crec).is_err(), "cold prefix len {len} should fail");
        }
    }

    #[test]
    fn record_parent_pos_handles_extended_zero_live_up_without_underflow() {
        // Craft a 4-byte-aligned hot record with `FLAG_LARGE_COUNTS`, `live_up_u8 = 255`,
        // `FLAG_PARENT_INLINE = 0`, and extended 16-bit `live_up = 0`.
        let mut rec = vec![0u8; 20];
        rec[4] = FLAG_LARGE_COUNTS; // deg = 0, parent_inline = false, large_counts = true
        rec[5] = 255; // triggers 16-bit live_up extension at byte 12..14 (zeroed -> live_up = 0)
        let rec_words = aligned_copy(&rec);
        let rec_bytes = bytemuck::cast_slice::<u32, u8>(&rec_words).to_vec();
        let data = V2Data {
            n: 1,
            hot_min: 0,
            hot_count: 1,
            hot_raw_bytes: rec.len(),
            hot_bytes: rec.len(),
            hot_ranks: MappedSlice::from_vec(vec![0]),
            hot_rank_pos: MappedSlice::from_vec(vec![0]),
            block_off: MappedSlice::from_vec(vec![0u64, rec.len() as u64]),
            rec_rel: MappedSlice::from_vec(vec![0u32]),
            records: MappedSlice::from_vec(rec_bytes),
        };
        assert_eq!(data.record_parent_pos(0), Some(NONE));
    }
}
