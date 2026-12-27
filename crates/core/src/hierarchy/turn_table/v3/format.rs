//! `SWTTCH03` lossless hybrid hot/cold junction-grouped Parametric Turn-Table CCH
//! binary format, zero-copy hot/cold climb & unpack views, witness lookup APIs,
//! and strict panic-free deep verification.

use super::super::super::Hierarchy;
use super::super::customize::front::WIT_DIRECT;
use super::super::v2::{
    DEG_MASK, FLAG_HAS_LOOPS, FLAG_LARGE_COUNTS, FLAG_LONG_ARC, FLAG_PARENT_INLINE, FLAG_WIDE_PORTS, LOOP_WIDE_ESCAPE, V2_BLOCK_MASK, V2_BLOCK_SHIFT,
    V2_BLOCK_SIZE, V2PinRanges, decode_uleb128, push_uleb128, rank_to_pos_lookup,
};
use super::ParametricSpec;
use super::envelope::{Seg, WitSegF32};
use super::spill::ParamLoopStore;
use crate::graph::{Graph, NONE};
use crate::sections::MappedSlice;
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 1-byte port code bitfields for `SWTTCH03`:
/// - Bit 7 (`0x80`): `PORT_MULTI_BIT` — `0` for 1-segment entry, `1` for `seg_len >= 2` (stored in `*_seg_lens`).
/// - Bits `0..=6` (`0x7F`): `0x00..=0x3F` = `(a << 3) | b` (`a < 8 && b < 8`), `0x7F` = wide `(a: u16, b: u16)`.
pub(crate) const PORT_MULTI_BIT: u8 = 0x80;
pub(crate) const PORT_VALUE_MASK: u8 = 0x7F;
pub(crate) const PORT_WIDE_ESCAPE: u8 = 0x7F;

/// One compact f32 affine cost segment `C(d) = w0 + l * d` (`8 bytes`, 4-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq)]
pub struct SegF32 {
    pub w0: f32,
    pub l: f32,
}

impl SegF32 {
    /// Evaluates `w0 + l * d` in `f32`.
    #[inline(always)]
    pub fn eval_f32(self, d: f32) -> f32 {
        self.w0 + self.l * d
    }

    /// Evaluates `w0 + l * d` in `f64`.
    #[inline(always)]
    pub fn eval_f64(self, d: f64) -> f64 {
        f64::from(self.w0) + f64::from(self.l) * d
    }

    #[inline(always)]
    pub(crate) fn to_f64(self) -> Seg {
        Seg {
            w0: f64::from(self.w0),
            l: f64::from(self.l),
        }
    }
}

/// Evaluation mode for a `SWTTCH03` parametric query at fixed `distance_influence = d`.
///
/// Every valid `SWTTCH03` lower envelope on `[d_min, d_max]` is stored sorted by
/// strictly decreasing slope (`l[0] > l[1] > ...`) with every segment active on
/// `[d_min, d_max]`, so at `d == d_min` the winning segment is `segs[0]` and at
/// `d == d_max` it is `segs[ns - 1]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvalMode {
    General,
    DMin,
    DMax,
}

/// IEEE-754 check equivalent to `x.is_finite() && x >= 0.0`, avoiding LLVM's
/// 12-instruction `llvm.is.fpclass` lowering on ARM64 while staying bit-exact
/// for all `f32` values (including `-0.0` and `f32::MAX`).
#[inline(always)]
pub(crate) fn is_nonneg_finite(x: f32) -> bool {
    let bits = x.to_bits();
    if bits < 0x7F80_0000 { true } else { is_neg_zero_cold(bits) }
}

#[cold]
#[inline(never)]
fn is_neg_zero_cold(bits: u32) -> bool {
    bits == 0x8000_0000
}

/// Evaluates a slice of [`SegF32`] segments at `d`, returning `(best_weight_f32, best_seg_idx)`.
/// Returns `(f32::INFINITY, 0)` if `segs` is empty, or `(f32::NAN, idx)` if any
/// segment evaluates to a non-finite or negative value (corrupt record guard).
#[inline(always)]
pub fn eval_entry_at(segs: &[SegF32], d: f32) -> (f32, usize) {
    if segs.is_empty() {
        return (f32::INFINITY, 0);
    }
    let mut best_w = segs[0].eval_f32(d);
    if !is_nonneg_finite(best_w) {
        return (f32::NAN, 0);
    }
    if segs.len() == 1 {
        return (best_w, 0);
    }
    let mut best_i = 0usize;
    for (i, s) in segs.iter().enumerate().skip(1) {
        let w = s.eval_f32(d);
        if !is_nonneg_finite(w) {
            return (f32::NAN, i);
        }
        if w < best_w {
            best_w = w;
            best_i = i;
        }
    }
    (best_w, best_i)
}

#[inline(never)]
pub(crate) fn eval_entry_multi_outline(segs: &[SegF32], d: f32) -> (f32, usize) {
    eval_entry_at(segs, d)
}

/// Evaluates a lower-envelope slice at `d` using an endpoint fast-path when
/// `mode` is `EvalMode::DMin` (`segs[0]`) or `EvalMode::DMax` (`segs[ns - 1]`).
#[inline(always)]
pub(crate) fn eval_entry_mode(segs: &[SegF32], d: f32, mode: EvalMode) -> (f32, usize) {
    if segs.is_empty() {
        return (f32::INFINITY, 0);
    }
    match mode {
        EvalMode::DMin => {
            let w = segs[0].eval_f32(d);
            if is_nonneg_finite(w) { (w, 0) } else { (f32::NAN, 0) }
        }
        EvalMode::DMax => {
            let idx = segs.len() - 1;
            let w = segs[idx].eval_f32(d);
            if is_nonneg_finite(w) { (w, idx) } else { (f32::NAN, idx) }
        }
        EvalMode::General => eval_entry_at(segs, d),
    }
}

/// Evaluates a slice of [`SegF32`] segments at `d` in `f64`, returning `(best_weight_f64, best_seg_idx)`.
#[inline(always)]
pub fn eval_entry_at_f64(segs: &[SegF32], d: f64) -> (f64, usize) {
    if segs.is_empty() {
        return (f64::INFINITY, 0);
    }
    if segs.len() == 1 {
        return (segs[0].eval_f64(d), 0);
    }
    let mut best_w = segs[0].eval_f64(d);
    let mut best_i = 0usize;
    for (i, s) in segs.iter().enumerate().skip(1) {
        let w = s.eval_f64(d);
        if w < best_w {
            best_w = w;
            best_i = i;
        }
    }
    (best_w, best_i)
}

/// Memory-mapped (or owned) `SWTTCH03` section payload inside [`super::super::TurnTable`].
pub struct V3Data {
    pub(crate) instance_id: u64,
    pub(crate) n: usize,
    pub(crate) spec: ParametricSpec,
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

static NEXT_V3_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

impl V3Data {
    #[inline]
    pub(crate) fn next_instance_id() -> u64 {
        NEXT_V3_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Returns the validated parametric specification of this sidecar.
    #[inline]
    pub fn spec(&self) -> &ParametricSpec {
        &self.spec
    }

    /// Selects the endpoint fast-path (`DMin` / `DMax`) when `d` matches the
    /// sidecar's interval boundaries exactly, else `General`.
    #[inline(always)]
    pub(crate) fn eval_mode(&self, d: f32) -> EvalMode {
        if d.to_bits() == self.spec.d_min.to_bits() {
            EvalMode::DMin
        } else if d.to_bits() == self.spec.d_max.to_bits() {
            EvalMode::DMax
        } else {
            EvalMode::General
        }
    }

    /// Number of junctions (`n`).
    #[inline]
    pub fn n_nodes(&self) -> usize {
        self.n
    }

    /// Number of 4-byte-aligned hot junctions (`pos < hot_count`).
    #[inline]
    pub fn hot_count(&self) -> usize {
        self.hot_count
    }

    /// Exact `O(log hot_count)` mapping from CH rank `r` to `SWTTCH03` record position `pos`.
    #[inline]
    pub fn rank_to_pos(&self, r: u32) -> u32 {
        rank_to_pos_lookup(self.n, &self.hot_ranks, &self.hot_rank_pos, r)
    }

    /// Panic-free bounds-checked `O(log hot_count)` mapping from CH rank `r` to
    /// `SWTTCH03` record position `pos in 0..self.n`.
    ///
    /// Returns `None` whenever `r >= self.n` or the looked-up `pos >= self.n`
    /// (which also rejects `NONE` / `u32::MAX` in lazy-loaded corrupt files).
    #[inline]
    pub fn rank_to_pos_checked(&self, r: u32) -> Option<u32> {
        let ru = r as usize;
        if ru >= self.n {
            return None;
        }
        let pos = match self.hot_ranks.binary_search(&r) {
            Ok(idx) => *self.hot_rank_pos.get(idx)?,
            Err(idx) => {
                let p = (self.n - 1 - ru).checked_add(idx)?;
                u32::try_from(p).ok()?
            }
        };
        ((pos as usize) < self.n).then_some(pos)
    }

    /// Whether record position `pos` lies in the 4-byte-aligned hot prefix.
    #[inline(always)]
    pub fn is_hot(&self, pos: u32) -> bool {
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
    #[inline(always)]
    pub fn record_node_id(&self, pos: u32) -> Option<u32> {
        let slice = self.record_bytes_checked(pos)?;
        let head = slice.get(0..4)?;
        let nid = u32::from_le_bytes(head.try_into().unwrap());
        (usize::try_from(nid).ok()? < self.n).then_some(nid)
    }

    /// Panic-free `FLAG_HAS_LOOPS` check on byte `+4` of record `pos`.
    #[inline(always)]
    pub fn record_has_loops(&self, pos: u32) -> bool {
        self.record_bytes_checked(pos)
            .and_then(|s| s.get(4))
            .is_some_and(|&f| (f & FLAG_HAS_LOOPS) != 0)
    }

    /// Panic-free header-only junction degree lookup (zero `.swmap` reads).
    #[inline(always)]
    pub fn record_deg(&self, pos: u32) -> Option<usize> {
        let slice = self.record_bytes_checked(pos)?;
        let flags_deg = *slice.get(4)?;
        let d3 = usize::from(flags_deg & DEG_MASK);
        if d3 < 7 {
            return Some(d3);
        }
        if (flags_deg & FLAG_LARGE_COUNTS) == 0 {
            return None;
        }
        let parent_inline = usize::from((flags_deg & FLAG_PARENT_INLINE) != 0);
        let off = if self.is_hot(pos) {
            16 + parent_inline * 4
        } else {
            let has_loops = usize::from((flags_deg & FLAG_HAS_LOOPS) != 0);
            6 + parent_inline * 4 + has_loops * 2
        };
        let b = slice.get(off..off + 2)?;
        Some(usize::from(u16::from_le_bytes(b.try_into().unwrap())))
    }

    /// Panic-free elimination-tree `parent_pos` lookup (zero `.hier` reads).
    #[inline]
    pub fn record_parent_pos(&self, pos: u32) -> Option<u32> {
        let slice = self.record_bytes_checked(pos)?;
        let flags_deg = *slice.get(4)?;
        let live_up_u8 = *slice.get(5)?;
        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        if self.is_hot(pos) {
            if slice.len() < 16 {
                return None;
            }
            if parent_inline {
                let p = u32::from_le_bytes(slice.get(16..20)?.try_into().unwrap());
                return (p == NONE || p < pos).then_some(p);
            }
            if live_up_u8 == 0 {
                return Some(NONE);
            }
            let mut cur = 16usize;
            let mut deg = usize::from(flags_deg & DEG_MASK);
            let mut live_up = usize::from(live_up_u8);
            if large_counts {
                let n_loops_u8 = slice[6];
                let n_loop_wits_u8 = slice[7];
                let tot_up_e_u16 = u16::from_le_bytes([slice[8], slice[9]]);
                let tot_dn_e_u16 = u16::from_le_bytes([slice[10], slice[11]]);
                let tot_up_s_u16 = u16::from_le_bytes([slice[12], slice[13]]);
                let tot_dn_s_u16 = u16::from_le_bytes([slice[14], slice[15]]);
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
                if tot_up_e_u16 == 65535 {
                    cur += 4;
                }
                if tot_dn_e_u16 == 65535 {
                    cur += 4;
                }
                if tot_up_s_u16 == 65535 {
                    cur += 4;
                }
                if tot_dn_s_u16 == 65535 {
                    cur += 4;
                }
                cur = (cur + 3) & !3;
            }
            if live_up == 0 {
                return Some(NONE);
            }
            let t_raw_bytes = deg.checked_mul(deg)?.checked_mul(4)?;
            let last_head_off = cur.checked_add(t_raw_bytes)?.checked_add(live_up.checked_sub(1)?.checked_mul(4)?)?;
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
    /// Never dereferences unpack-only witness pages (`up_mids`, `down_mids`, `loop_wits`).
    #[inline]
    pub fn hot_climb(&self, pos: u32) -> Option<HotClimbViewV3<'_>> {
        if !self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        HotClimbViewV3::parse(pos, self.n as u32, raw)
    }

    /// Lightweight `O(1)` climb view over a hot record (`pos < hot_count`) that
    /// defers `seg_lens` / `wide_ports` resolution to the scanned direction only.
    #[inline]
    pub(crate) fn hot_climb_fast(&self, pos: u32) -> Option<HotClimbFastV3<'_>> {
        if !self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        HotClimbFastV3::parse(pos, self.n as u32, raw)
    }

    /// Direct header-only turn matrix evaluation `T^*_v(d)` for a hot record
    /// (`pos < hot_count`) without parsing arc heads, ports, or segment lengths.
    ///
    /// When the record has no lower-loop overrides, returns `t_raw` zero-copy.
    #[inline]
    pub(crate) fn hot_turns_at<'a>(&'a self, pos: u32, deg_expected: usize, d: f32, mode: EvalMode, out: &'a mut Vec<f32>) -> Option<&'a [f32]> {
        if !self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        if (raw.as_ptr() as usize & 3) != 0 || raw.len() < 16 {
            return None;
        }
        let flags_deg = raw[4];
        let live_up_u8 = raw[5];
        let n_loops_u8 = raw[6];
        let n_loop_wits_u8 = raw[7];
        let tot_up_e_u16 = u16::from_le_bytes([raw[8], raw[9]]);
        let tot_dn_e_u16 = u16::from_le_bytes([raw[10], raw[11]]);
        let tot_up_s_u16 = u16::from_le_bytes([raw[12], raw[13]]);
        let tot_dn_s_u16 = u16::from_le_bytes([raw[14], raw[15]]);

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 16usize + usize::from(parent_inline) * 4;
        let mut deg = usize::from(flags_deg & DEG_MASK);
        let mut live_up = usize::from(live_up_u8);
        let mut n_loops = usize::from(n_loops_u8);
        let mut tot_up_segs = usize::from(tot_up_s_u16);
        let mut tot_dn_segs = usize::from(tot_dn_s_u16);
        if large_counts {
            if deg == 7 {
                deg = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if live_up == 255 {
                live_up = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loops == 255 {
                n_loops = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loop_wits_u8 == 255 {
                cur += 2;
            }
            if tot_up_e_u16 == 65535 {
                cur += 4;
            }
            if tot_dn_e_u16 == 65535 {
                cur += 4;
            }
            if tot_up_segs == 65535 {
                tot_up_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_dn_segs == 65535 {
                tot_dn_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            cur = (cur + 3) & !3;
        }
        if deg != deg_expected {
            return None;
        }
        let t_raw_len = deg.checked_mul(deg)?;
        let t_raw_end = cur.checked_add(t_raw_len.checked_mul(4)?)?;
        let t_raw: &[f32] = if t_raw_len == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..t_raw_end)?).ok()?
        };
        if !has_loops {
            return Some(t_raw);
        }
        cur = t_raw_end
            .checked_add(live_up.checked_mul(4)?)?
            .checked_add(tot_up_segs.checked_mul(8)?)?
            .checked_add(tot_dn_segs.checked_mul(8)?)?;
        let tot_ls = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
        cur += 4;
        let ls_end = cur.checked_add(tot_ls.checked_mul(8)?)?;
        let loop_segs: &[SegF32] = if tot_ls == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..ls_end)?).ok()?
        };
        let loop_meta = raw.get(ls_end..)?;
        out.clear();
        out.extend_from_slice(t_raw);
        let mut mcur = 0usize;
        let mut scur = 0usize;
        for _ in 0..n_loops {
            let (p, q) = read_compact_pq_opt(loop_meta, &mut mcur)?;
            let ns = read_loop_seg_len_opt(loop_meta, &mut mcur)?;
            let sl = loop_segs.get(scur..scur.checked_add(ns)?)?;
            scur += ns;
            let (w, _) = eval_entry_mode(sl, d, mode);
            let idx = usize::from(p).checked_mul(deg)?.checked_add(usize::from(q))?;
            let cell = out.get_mut(idx)?;
            if w.is_nan() || w < 0.0 {
                return None;
            }
            if w < *cell {
                *cell = w;
            }
        }
        Some(out.as_slice())
    }

    /// Decodes the climb payload of a cold record (`pos >= hot_count`) into `buf`
    /// without decoding unpack-only witness bytes (`sc_bits`, `mids_delta`, `loop_wits_delta`).
    #[inline]
    pub fn cold_climb<'a>(&'a self, pos: u32, buf: &'a mut ColdClimbBufV3) -> Option<ColdClimbViewV3<'a>> {
        if self.is_hot(pos) {
            return None;
        }
        let raw = self.record_bytes_checked(pos)?;
        ColdClimbViewV3::parse(pos, self.n as u32, raw, buf)
    }

    /// Evaluates the closed turn matrix `T^*_v(d)` for `pos` into `out` (`len = deg * deg`).
    ///
    /// For hot records (`pos < hot_count`), uses the embedded `t_raw` (`raw_turns` ignored).
    /// For cold records (`pos >= hot_count`), starts from `raw_turns` (required, len `deg * deg`).
    pub fn eval_loop_matrix_at(&self, pos: u32, d: f32, raw_turns: Option<&[f32]>, out: &mut Vec<f32>) -> Option<()> {
        if self.is_hot(pos) {
            let rec = self.hot_climb(pos)?;
            rec.eval_loop_matrix_at(d, out);
            Some(())
        } else {
            let mut buf = ColdClimbBufV3::default();
            let rec = self.cold_climb(pos, &mut buf)?;
            let raw = raw_turns?;
            if raw.len() != rec.deg * rec.deg {
                return None;
            }
            rec.eval_loop_matrix_at(raw, d, out);
            Some(())
        }
    }

    /// Resolves `(seg, mid_pos)` (`mid_pos == NONE` for `WIT_DIRECT`) for the `seg_idx`-th
    /// segment of entry `(a, b)` on record `pos` toward higher ancestor `head_pos < pos`.
    pub fn lookup_witness_v3(&self, pos: u32, head_pos: u32, upward: bool, a: u16, b: u16, seg_idx: usize) -> Option<(SegF32, u32)> {
        if head_pos >= pos {
            return None;
        }
        if self.is_hot(pos) {
            let rec = self.hot_climb(pos)?;
            let arc_idx = rec.find_arc(head_pos)?;
            let (entry_off, entry_cnt) = rec.arc_entry_range(arc_idx, upward)?;
            let tail = rec.unpack_tail()?;
            let (ports, seg_lens, segs, mids) = if upward {
                (rec.up_ports, rec.up_seg_lens, rec.up_segs, tail.up_mids)
            } else {
                (rec.down_ports, rec.down_seg_lens, rec.down_segs, tail.down_mids)
            };
            let has_wide = (rec.flags_deg & FLAG_WIDE_PORTS) != 0;
            let mut wide_cur = if has_wide {
                let before = if upward {
                    count_wide_ports(&rec.up_ports[..entry_off])
                } else {
                    count_wide_ports(rec.up_ports) + count_wide_ports(&rec.down_ports[..entry_off])
                };
                before * 4
            } else {
                0
            };
            let (mut sl_cur, mut seg_cur) = advance_seg_cursor(&ports[..entry_off], seg_lens)?;
            for i in 0..entry_cnt {
                let idx = entry_off + i;
                let (ea, eb, is_multi) = decode_one_port_v3(ports[idx], rec.wide_ports, &mut wide_cur)?;
                let ns = if is_multi { read_seg_len_multi_opt(seg_lens, &mut sl_cur)? } else { 1 };
                if ea == a && eb == b {
                    if seg_idx >= ns {
                        return None;
                    }
                    let flat = seg_cur + seg_idx;
                    return Some((*segs.get(flat)?, *mids.get(flat)?));
                }
                seg_cur = seg_cur.checked_add(ns)?;
            }
            None
        } else {
            let bytes = self.record_bytes_checked(pos)?;
            lookup_cold_witness_v3(pos, bytes, head_pos, upward, a, b, seg_idx)
        }
    }

    /// Resolves loop override `(p, q)` segment `seg_idx` at `pos` AND fills `wits_out`
    /// with the sorted deduplicated lower excursion witness positions (`w_pos > pos`)
    /// needed for exact loop unpacking.
    ///
    /// Returns `Some(seg)` if `(p, q)` exists and `seg_idx < seg_len`, or `None` otherwise.
    pub fn lookup_loop_witness_v3(&self, pos: u32, p: u16, q: u16, seg_idx: usize, wits_out: &mut Vec<u32>) -> Option<SegF32> {
        wits_out.clear();
        if self.is_hot(pos) {
            let rec = self.hot_climb(pos)?;
            if !rec.has_loops() {
                return None;
            }
            let segs = rec.find_loop_segs(p, q)?;
            let seg = *segs.get(seg_idx)?;
            let tail = rec.unpack_tail()?;
            wits_out.extend_from_slice(tail.loop_wits);
            Some(seg)
        } else {
            let bytes = self.record_bytes_checked(pos)?;
            lookup_cold_loop_witness_v3(pos, bytes, p, q, seg_idx, wits_out)
        }
    }

    /// Contiguous byte slices for the pinned hot working set (`sidewinder pin`).
    pub fn hot_pin_ranges(&self) -> V2PinRanges<'_> {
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

    /// Total bytes across all five `SWTTCH03` data sections.
    pub fn bytes(&self) -> usize {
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
// Primitive Encodings & Strict Decoders
// ============================================================================

#[inline(always)]
pub(crate) fn pack_v3_port(a: u16, b: u16, is_multi: bool) -> u8 {
    let multi = if is_multi { PORT_MULTI_BIT } else { 0 };
    if a < 8 && b < 8 {
        multi | ((a as u8) << 3) | (b as u8)
    } else {
        multi | PORT_WIDE_ESCAPE
    }
}

#[inline(always)]
fn count_wide_ports(ports: &[u8]) -> usize {
    ports.iter().filter(|&&c| (c & PORT_VALUE_MASK) == PORT_WIDE_ESCAPE).count()
}

#[inline(always)]
fn push_long_arc_ext(buf: &mut Vec<u8>, cnt: usize) -> Result<()> {
    debug_assert!(cnt >= 15);
    if cnt < 255 {
        buf.push(cnt as u8);
    } else {
        buf.push(0xFF);
        let cnt_u32 = u32::try_from(cnt).context("SWTTCH03 arc entry count exceeds u32::MAX")?;
        buf.extend_from_slice(&cnt_u32.to_le_bytes());
    }
    Ok(())
}

#[inline(always)]
fn push_seg_len_multi(buf: &mut Vec<u8>, seg_len: u16) {
    debug_assert!(seg_len >= 2);
    if seg_len < 255 {
        buf.push(seg_len as u8);
    } else {
        buf.push(0xFF);
        buf.extend_from_slice(&seg_len.to_le_bytes());
    }
}

#[inline(always)]
fn push_loop_seg_len(buf: &mut Vec<u8>, seg_len: u16) {
    debug_assert!(seg_len >= 1);
    if seg_len < 255 {
        buf.push(seg_len as u8);
    } else {
        buf.push(0xFF);
        buf.extend_from_slice(&seg_len.to_le_bytes());
    }
}

#[inline(always)]
fn push_compact_pq(buf: &mut Vec<u8>, p: u16, q: u16) {
    if p < 16 && q < 16 && !(p == 15 && q == 15) {
        buf.push(((p as u8) << 4) | (q as u8));
    } else {
        buf.push(LOOP_WIDE_ESCAPE);
        buf.extend_from_slice(&p.to_le_bytes());
        buf.extend_from_slice(&q.to_le_bytes());
    }
}

#[inline(always)]
fn pad_to_4(buf: &mut Vec<u8>, base: usize) {
    let rem = (buf.len() - base) & 3;
    if rem != 0 {
        buf.resize(buf.len() + (4 - rem), 0);
    }
}

#[inline(always)]
fn read_u8(bytes: &[u8], cur: &mut usize) -> Result<u8> {
    let b = *bytes.get(*cur).context("unexpected EOF reading u8 in SWTTCH03 record")?;
    *cur += 1;
    Ok(b)
}

#[inline(always)]
fn read_u16(bytes: &[u8], cur: &mut usize) -> Result<u16> {
    let end = cur.checked_add(2).context("u16 offset overflow")?;
    let sl = bytes.get(*cur..end).context("unexpected EOF reading u16 in SWTTCH03 record")?;
    *cur = end;
    Ok(u16::from_le_bytes(sl.try_into().unwrap()))
}

#[inline(always)]
fn read_u32(bytes: &[u8], cur: &mut usize) -> Result<u32> {
    let end = cur.checked_add(4).context("u32 offset overflow")?;
    let sl = bytes.get(*cur..end).context("unexpected EOF reading u32 in SWTTCH03 record")?;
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
    let sl = bytes.get(*cur..end).context("unexpected EOF in SWTTCH03 record")?;
    *cur = end;
    Ok(sl)
}

fn take_aligned_slice<'a, T: Pod>(bytes: &'a [u8], cur: &mut usize, count: usize) -> Result<&'a [T]> {
    if count == 0 {
        return Ok(&[]);
    }
    let byte_len = count.checked_mul(std::mem::size_of::<T>()).context("aligned slice byte length overflow")?;
    let end = cur.checked_add(byte_len).context("aligned slice offset overflow")?;
    let raw = bytes.get(*cur..end).context("unexpected EOF reading aligned SWTTCH03 hot slice")?;
    let typed = bytemuck::try_cast_slice(raw).map_err(|e| anyhow::anyhow!("misaligned SWTTCH03 hot slice: {e:?}"))?;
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

#[inline(always)]
fn read_long_arc_ext_opt(bytes: &[u8], cur: &mut usize) -> Option<usize> {
    let b = *bytes.get(*cur)?;
    *cur += 1;
    if b < 0xFF {
        (b >= 15).then_some(usize::from(b))
    } else {
        let end = cur.checked_add(4)?;
        let sl = bytes.get(*cur..end)?;
        *cur = end;
        let v = u32::from_le_bytes(sl.try_into().unwrap());
        (v >= 255).then_some(v as usize)
    }
}

#[inline(always)]
fn read_seg_len_multi(bytes: &[u8], cur: &mut usize) -> Result<usize> {
    let b = read_u8(bytes, cur)?;
    if b < 0xFF {
        ensure!(b >= 2, "non-canonical multi seg_len byte {b} < 2");
        Ok(usize::from(b))
    } else {
        let v = read_u16(bytes, cur)?;
        ensure!(v >= 255, "non-canonical multi seg_len u16 {v} < 255");
        Ok(usize::from(v))
    }
}

#[inline(always)]
fn read_seg_len_multi_opt(bytes: &[u8], cur: &mut usize) -> Option<usize> {
    let b = *bytes.get(*cur)?;
    *cur += 1;
    if b < 0xFF {
        (b >= 2).then_some(usize::from(b))
    } else {
        let end = cur.checked_add(2)?;
        let sl = bytes.get(*cur..end)?;
        *cur = end;
        let v = u16::from_le_bytes(sl.try_into().unwrap());
        (v >= 255).then_some(usize::from(v))
    }
}

#[inline(always)]
fn read_loop_seg_len(bytes: &[u8], cur: &mut usize) -> Result<usize> {
    let b = read_u8(bytes, cur)?;
    if b < 0xFF {
        ensure!(b >= 1, "invalid loop seg_len 0");
        Ok(usize::from(b))
    } else {
        let v = read_u16(bytes, cur)?;
        ensure!(v >= 255, "non-canonical loop seg_len u16 {v} < 255");
        Ok(usize::from(v))
    }
}

#[inline(always)]
fn read_loop_seg_len_opt(bytes: &[u8], cur: &mut usize) -> Option<usize> {
    let b = *bytes.get(*cur)?;
    *cur += 1;
    if b < 0xFF {
        (b >= 1).then_some(usize::from(b))
    } else {
        let end = cur.checked_add(2)?;
        let sl = bytes.get(*cur..end)?;
        *cur = end;
        let v = u16::from_le_bytes(sl.try_into().unwrap());
        (v >= 255).then_some(usize::from(v))
    }
}

#[inline(always)]
fn read_compact_pq_opt(bytes: &[u8], cur: &mut usize) -> Option<(u16, u16)> {
    let pq = *bytes.get(*cur)?;
    *cur += 1;
    if pq != LOOP_WIDE_ESCAPE {
        Some((u16::from(pq >> 4), u16::from(pq & 0x0F)))
    } else {
        let end = cur.checked_add(4)?;
        let sl = bytes.get(*cur..end)?;
        *cur = end;
        Some((u16::from_le_bytes([sl[0], sl[1]]), u16::from_le_bytes([sl[2], sl[3]])))
    }
}

#[inline(always)]
fn decode_one_port_v3(code: u8, wide_ports: &[u8], wide_cur: &mut usize) -> Option<(u16, u16, bool)> {
    let is_multi = (code & PORT_MULTI_BIT) != 0;
    let val = code & PORT_VALUE_MASK;
    if val != PORT_WIDE_ESCAPE {
        if val >= 0x40 {
            return None;
        }
        Some((u16::from(val >> 3), u16::from(val & 0x07), is_multi))
    } else {
        let end = wide_cur.checked_add(4)?;
        let sl = wide_ports.get(*wide_cur..end)?;
        *wide_cur = end;
        let a = u16::from_le_bytes([sl[0], sl[1]]);
        let b = u16::from_le_bytes([sl[2], sl[3]]);
        Some((a, b, is_multi))
    }
}

#[inline(always)]
fn read_seg_f32_unaligned(bytes: &[u8], seg_idx: usize) -> SegF32 {
    let off = seg_idx * 8;
    let w0 = f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
    let l = f32::from_le_bytes([bytes[off + 4], bytes[off + 5], bytes[off + 6], bytes[off + 7]]);
    SegF32 { w0, l }
}

#[inline(never)]
fn eval_unaligned_segs_multi_outline(seg_bytes: &[u8], seg_base: usize, ns: usize, d: f32) -> (f32, usize) {
    eval_unaligned_segs_at(seg_bytes, seg_base, ns, d)
}

/// Evaluates `ns` unaligned LE `SegF32` segments starting at `seg_base` inside `seg_bytes`.
/// Returns `(f32::NAN, idx)` if any segment evaluates to a non-finite or negative value.
#[inline(always)]
fn eval_unaligned_segs_at(seg_bytes: &[u8], seg_base: usize, ns: usize, d: f32) -> (f32, usize) {
    debug_assert!(ns >= 1);
    let s0 = read_seg_f32_unaligned(seg_bytes, seg_base);
    let mut best_w = s0.eval_f32(d);
    if !is_nonneg_finite(best_w) {
        return (f32::NAN, 0);
    }
    let mut best_i = 0usize;
    for k in 1..ns {
        let s = read_seg_f32_unaligned(seg_bytes, seg_base + k);
        let w = s.eval_f32(d);
        if !is_nonneg_finite(w) {
            return (f32::NAN, k);
        }
        if w < best_w {
            best_w = w;
            best_i = k;
        }
    }
    (best_w, best_i)
}

/// Branchless 8-byte SWAR count of `PORT_MULTI_BIT` (`0x80`) set in `ports`.
#[inline(always)]
fn count_multi_ports_swar(ports: &[u8]) -> usize {
    const MSB_MASK: u64 = 0x8080_8080_8080_8080;
    let mut count = 0usize;
    let (chunks, rem) = ports.as_chunks::<8>();
    for ch in chunks {
        let w = u64::from_ne_bytes(*ch);
        count += (w & MSB_MASK).count_ones() as usize;
    }
    for &b in rem {
        count += usize::from(b >> 7);
    }
    count
}

/// Returns `true` if every byte in `bytes` is a non-escaped multi-segment count (`2..=254`).
#[inline(always)]
fn all_simple_seg_lens(bytes: &[u8]) -> bool {
    let mut ok = true;
    for &b in bytes {
        ok &= (b >= 2) & (b != 0xFF);
    }
    ok
}

/// Locates the `seg_lens` slice for `ports` inside `rest` and reports whether
/// every multi-segment count is a single non-escaped byte (`2..=254`), using
/// branchless 8-byte SWAR counting on the common path.
#[inline(always)]
fn seg_lens_slice_for<'a>(ports: &[u8], tot_entries: usize, tot_segs: usize, rest: &'a [u8]) -> Option<(&'a [u8], bool)> {
    if tot_segs == tot_entries {
        return Some((&[], true));
    }
    let n_multi = count_multi_ports_swar(ports);
    if n_multi == 0 {
        return Some((&[], true));
    }
    let cand = rest.get(..n_multi)?;
    if all_simple_seg_lens(cand) {
        return Some((cand, true));
    }
    let mut cur = 0usize;
    for _ in 0..n_multi {
        let _ = read_seg_len_multi_opt(rest, &mut cur)?;
    }
    Some((&rest[..cur], false))
}

/// Like [`seg_lens_slice_for`], also returning the exact total segment count
/// summed over `ports` (for `HotClimbViewV3` validation and `ColdClimbViewV3::parse`).
#[inline(always)]
fn seg_lens_slice_and_sum<'a>(ports: &[u8], rest: &'a [u8]) -> Option<(&'a [u8], usize, bool)> {
    let n_multi = count_multi_ports_swar(ports);
    if n_multi == 0 {
        return Some((&[], ports.len(), true));
    }
    let cand = rest.get(..n_multi)?;
    if all_simple_seg_lens(cand) {
        let mut sum_multi = 0usize;
        for &b in cand {
            sum_multi += usize::from(b);
        }
        let tot = (ports.len() - n_multi).checked_add(sum_multi)?;
        return Some((cand, tot, true));
    }
    let mut cur = 0usize;
    let mut sum_multi = 0usize;
    for _ in 0..n_multi {
        let ns = read_seg_len_multi_opt(rest, &mut cur)?;
        sum_multi = sum_multi.checked_add(ns)?;
    }
    let tot = (ports.len() - n_multi).checked_add(sum_multi)?;
    Some((&rest[..cur], tot, false))
}

/// Advances `(sl_cur, seg_cur)` across a skipped contiguous range of `ports`
/// reading directly from `seg_rest` (handles both simple 1-byte and `0xFF` u16 escapes).
#[inline(always)]
fn skip_ports_from_rest(ports: &[u8], seg_rest: &[u8], sl_cur: &mut usize, seg_cur: &mut usize) -> bool {
    let cnt = ports.len();
    if cnt == 0 {
        return true;
    }
    let n_multi = count_multi_ports_swar(ports);
    if n_multi == 0 {
        *seg_cur += cnt;
        return true;
    }
    let end_sl = *sl_cur + n_multi;
    if let Some(cand) = seg_rest.get(*sl_cur..end_sl)
        && all_simple_seg_lens(cand)
    {
        let mut sum_multi = 0usize;
        for &b in cand {
            sum_multi += usize::from(b);
        }
        *sl_cur = end_sl;
        *seg_cur += (cnt - n_multi) + sum_multi;
        return true;
    }
    let mut sum_multi = 0usize;
    for _ in 0..n_multi {
        let Some(ns) = read_seg_len_multi_opt(seg_rest, sl_cur) else {
            return false;
        };
        sum_multi += ns;
    }
    *seg_cur += (cnt - n_multi) + sum_multi;
    true
}

/// Advances `(seg_lens_cursor, seg_cursor)` across `ports` slice.
#[inline]
fn advance_seg_cursor(ports: &[u8], seg_lens: &[u8]) -> Option<(usize, usize)> {
    let mut sl_cur = 0usize;
    let mut seg_cur = 0usize;
    for &code in ports {
        if (code & PORT_MULTI_BIT) != 0 {
            let ns = read_seg_len_multi_opt(seg_lens, &mut sl_cur)?;
            seg_cur = seg_cur.checked_add(ns)?;
        } else {
            seg_cur = seg_cur.checked_add(1)?;
        }
    }
    Some((sl_cur, seg_cur))
}

/// Counts set bits strictly before `bit_idx` in a packed bitset `bits`.
#[inline]
fn count_bits_before(bits: &[u8], bit_idx: usize) -> usize {
    let full_bytes = bit_idx >> 3;
    let rem_bits = bit_idx & 7;
    let mut ones = 0usize;
    for &b in &bits[..full_bytes] {
        ones += b.count_ones() as usize;
    }
    if rem_bits > 0 {
        let mask = (1u8 << rem_bits) - 1;
        ones += (bits[full_bytes] & mask).count_ones() as usize;
    }
    ones
}

// ============================================================================
// Record Encoding (Hot & Cold `SWTTCH03`)
// ============================================================================

/// One entry header referencing a contiguous slice of `SegF32` / witness `mid_pos` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct V3EntryMeta {
    pub(crate) a: u16,
    pub(crate) b: u16,
    pub(crate) seg_start: u32,
    pub(crate) seg_len: u16,
}

/// One live upward arc of vertex `x_pos`, referencing entry slices in flat buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct V3ArcRange {
    pub(crate) y_pos: u32,
    pub(crate) up_lo: usize,
    pub(crate) up_hi: usize,
    pub(crate) dn_lo: usize,
    pub(crate) dn_hi: usize,
}

/// One parametric lower-loop override `(p, q)` referencing a contiguous slice in `loop_segs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V3LoopSpan {
    pub p: u16,
    pub q: u16,
    pub seg_start: u32,
    pub seg_len: u16,
}

/// Escape counts emitted while encoding one `SWTTCH03` record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct V3EncodeStats {
    pub(crate) wide_ports: u64,
    pub(crate) long_arcs: u64,
}

/// Per-vertex summary returned alongside encoded `SWTTCH03` record bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VertexV3DirStats {
    pub(crate) empty_dirs: u64,
    pub(crate) single_dirs: u64,
    pub(crate) multi_dirs: u64,
    pub(crate) up_entries: u64,
    pub(crate) down_entries: u64,
    pub(crate) up_segments: u64,
    pub(crate) down_segments: u64,
    pub(crate) wide_ports: u64,
    pub(crate) long_arcs: u64,
    pub(crate) loop_nodes: u64,
    pub(crate) loop_entries: u64,
    pub(crate) loop_segments: u64,
}

/// Encodes one 4-byte-aligned **Hot Record** (`pos < hot_count`) into `out`.
///
/// - `arcs_asc` must be strictly ascending by `y_pos < x_pos` with every arc live.
/// - `loops` must be strictly ascending by `(p, q)` with `seg_len >= 1`.
/// - `loop_wits_asc` must be strictly ascending with every `w_pos > x_pos`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_hot_record_v3(
    x_pos: u32,
    node_id: u32,
    deg: usize,
    parent_pos: u32,
    t_raw: &[f32],
    arcs_asc: &[V3ArcRange],
    up_entries: &[V3EntryMeta],
    up_segs: &[SegF32],
    up_mids: &[u32],
    dn_entries: &[V3EntryMeta],
    dn_segs: &[SegF32],
    dn_mids: &[u32],
    loops: &[V3LoopSpan],
    loop_segs: &[SegF32],
    loop_wits_asc: &[u32],
    out: &mut Vec<u8>,
) -> Result<V3EncodeStats> {
    let rec_start = out.len();
    let deg_u16 = u16::try_from(deg).context("junction degree exceeds u16::MAX")?;
    ensure!(t_raw.len() == deg * deg, "hot t_raw length mismatch");
    ensure!(up_segs.len() == up_mids.len() && dn_segs.len() == dn_mids.len(), "seg/mid length mismatch");

    let live_up = arcs_asc.len();
    let live_up_u16 = u16::try_from(live_up).context("live_up exceeds u16::MAX")?;
    let n_loops = loops.len();
    let n_loops_u16 = u16::try_from(n_loops).context("n_loops exceeds u16::MAX")?;
    let n_loop_wits = if n_loops > 0 { loop_wits_asc.len() } else { 0 };
    let n_loop_wits_u16 = u16::try_from(n_loop_wits).context("n_loop_wits exceeds u16::MAX")?;

    let mut tot_up_entries = 0usize;
    let mut tot_dn_entries = 0usize;
    let mut tot_up_segs = 0usize;
    let mut tot_dn_segs = 0usize;
    let mut has_long_arc = false;
    let mut has_wide_ports = false;
    let mut prev_y: Option<u32> = None;

    for arc in arcs_asc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        ensure!(uc + dc > 0, "empty arc passed to encode_hot_record_v3");
        ensure!(arc.y_pos < x_pos, "hot upward arc y_pos={} >= x_pos={x_pos}", arc.y_pos);
        if let Some(py) = prev_y {
            ensure!(arc.y_pos > py, "hot arcs must be strictly ascending by y_pos");
        }
        prev_y = Some(arc.y_pos);
        if uc >= 15 || dc >= 15 {
            has_long_arc = true;
        }
        tot_up_entries += uc;
        tot_dn_entries += dc;
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            ensure!(e.seg_len >= 1, "zero-segment up entry");
            tot_up_segs += usize::from(e.seg_len);
            if e.a >= 8 || e.b >= 8 {
                has_wide_ports = true;
            }
        }
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            ensure!(e.seg_len >= 1, "zero-segment down entry");
            tot_dn_segs += usize::from(e.seg_len);
            if e.a >= 8 || e.b >= 8 {
                has_wide_ports = true;
            }
        }
    }

    let tot_up_e_u32 = u32::try_from(tot_up_entries).context("tot_up_entries exceeds u32::MAX")?;
    let tot_dn_e_u32 = u32::try_from(tot_dn_entries).context("tot_dn_entries exceeds u32::MAX")?;
    let tot_up_s_u32 = u32::try_from(tot_up_segs).context("tot_up_segs exceeds u32::MAX")?;
    let tot_dn_s_u32 = u32::try_from(tot_dn_segs).context("tot_dn_segs exceeds u32::MAX")?;

    let parent_in_live = parent_pos != NONE && arcs_asc.last().is_some_and(|a| a.y_pos == parent_pos);
    let parent_inline = parent_pos != NONE && !parent_in_live;
    if parent_inline {
        ensure!(parent_pos < x_pos, "inline parent_pos={parent_pos} >= x_pos={x_pos}");
    }
    let has_loops = n_loops > 0;
    let large_counts = deg >= 7
        || live_up >= 255
        || n_loops >= 255
        || n_loop_wits >= 255
        || tot_up_entries >= 65535
        || tot_dn_entries >= 65535
        || tot_up_segs >= 65535
        || tot_dn_segs >= 65535;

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

    // Fixed Header (+0..+16)
    out.extend_from_slice(&node_id.to_le_bytes());
    out.push(flags_deg);
    out.push(live_up.min(255) as u8);
    out.push(n_loops.min(255) as u8);
    out.push(n_loop_wits.min(255) as u8);
    out.extend_from_slice(&(tot_up_entries.min(65535) as u16).to_le_bytes());
    out.extend_from_slice(&(tot_dn_entries.min(65535) as u16).to_le_bytes());
    out.extend_from_slice(&(tot_up_segs.min(65535) as u16).to_le_bytes());
    out.extend_from_slice(&(tot_dn_segs.min(65535) as u16).to_le_bytes());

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
        if tot_up_entries >= 65535 {
            out.extend_from_slice(&tot_up_e_u32.to_le_bytes());
        }
        if tot_dn_entries >= 65535 {
            out.extend_from_slice(&tot_dn_e_u32.to_le_bytes());
        }
        if tot_up_segs >= 65535 {
            out.extend_from_slice(&tot_up_s_u32.to_le_bytes());
        }
        if tot_dn_segs >= 65535 {
            out.extend_from_slice(&tot_dn_s_u32.to_le_bytes());
        }
        pad_to_4(out, rec_start);
    }

    // CLIMB PAYLOAD: 4-byte-aligned arrays first
    out.extend_from_slice(bytemuck::cast_slice(t_raw));
    for arc in arcs_asc {
        out.extend_from_slice(&arc.y_pos.to_le_bytes());
    }
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&up_segs[s0..s1]));
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&dn_segs[s0..s1]));
        }
    }
    if has_loops {
        let mut tot_loop_segs = 0usize;
        for l in loops {
            ensure!(l.seg_len >= 1, "zero-segment loop entry");
            tot_loop_segs += usize::from(l.seg_len);
        }
        let tot_ls_u32 = u32::try_from(tot_loop_segs).context("tot_loop_segs exceeds u32::MAX")?;
        out.extend_from_slice(&tot_ls_u32.to_le_bytes());
        for l in loops {
            let s0 = l.seg_start as usize;
            let s1 = s0 + usize::from(l.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&loop_segs[s0..s1]));
        }
        for l in loops {
            push_compact_pq(out, l.p, l.q);
            push_loop_seg_len(out, l.seg_len);
        }
    }

    // CLIMB PAYLOAD: byte arrays
    let mut stats = V3EncodeStats::default();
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
                push_long_arc_ext(out, uc)?;
                stats.long_arcs += 1;
            }
            if dc >= 15 {
                push_long_arc_ext(out, dc)?;
                stats.long_arcs += 1;
            }
        }
    }
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.push(pack_v3_port(e.a, e.b, e.seg_len > 1));
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.push(pack_v3_port(e.a, e.b, e.seg_len > 1));
        }
    }
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            if e.seg_len > 1 {
                push_seg_len_multi(out, e.seg_len);
            }
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            if e.seg_len > 1 {
                push_seg_len_multi(out, e.seg_len);
            }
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

    // UNPACK-ONLY PAYLOAD (4-byte aligned; never touched during climb)
    for arc in arcs_asc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &up_mids[s0..s1] {
                ensure!(mid == NONE || mid > x_pos, "hot up witness mid={mid} <= x_pos={x_pos}");
                out.extend_from_slice(&mid.to_le_bytes());
            }
        }
    }
    for arc in arcs_asc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &dn_mids[s0..s1] {
                ensure!(mid == NONE || mid > x_pos, "hot down witness mid={mid} <= x_pos={x_pos}");
                out.extend_from_slice(&mid.to_le_bytes());
            }
        }
    }
    if has_loops {
        for &w_pos in loop_wits_asc {
            ensure!(w_pos > x_pos, "hot loop witness w_pos={w_pos} <= x_pos={x_pos}");
            out.extend_from_slice(&w_pos.to_le_bytes());
        }
    }
    debug_assert_eq!((out.len() - rec_start) & 3, 0);
    Ok(stats)
}

/// Encodes one byte-packed **Cold Record** (`pos >= hot_count`) into `out`.
///
/// - `arcs_desc` must be strictly descending by `y_pos < x_pos` with every arc live.
/// - `loops` must be strictly ascending by `(p, q)` with `seg_len >= 1`.
/// - `loop_wits_asc` must be strictly ascending with every `w_pos > x_pos`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_cold_record_v3(
    x_pos: u32,
    node_id: u32,
    deg: usize,
    parent_pos: u32,
    arcs_desc: &[V3ArcRange],
    up_entries: &[V3EntryMeta],
    up_segs: &[SegF32],
    up_mids: &[u32],
    dn_entries: &[V3EntryMeta],
    dn_segs: &[SegF32],
    dn_mids: &[u32],
    loops: &[V3LoopSpan],
    loop_segs: &[SegF32],
    loop_wits_asc: &[u32],
    out: &mut Vec<u8>,
) -> Result<V3EncodeStats> {
    let deg_u16 = u16::try_from(deg).context("junction degree exceeds u16::MAX")?;
    ensure!(up_segs.len() == up_mids.len() && dn_segs.len() == dn_mids.len(), "seg/mid length mismatch");
    let live_up = arcs_desc.len();
    let live_up_u16 = u16::try_from(live_up).context("live_up exceeds u16::MAX")?;
    let n_loops = loops.len();
    let n_loops_u16 = u16::try_from(n_loops).context("n_loops exceeds u16::MAX")?;
    let n_loop_wits = if n_loops > 0 { loop_wits_asc.len() } else { 0 };
    let n_loop_wits_u16 = u16::try_from(n_loop_wits).context("n_loop_wits exceeds u16::MAX")?;

    let mut tot_up_segs = 0usize;
    let mut tot_dn_segs = 0usize;
    let mut has_long_arc = false;
    let mut has_wide_ports = false;
    let mut prev_y = x_pos;

    for arc in arcs_desc {
        let uc = arc.up_hi - arc.up_lo;
        let dc = arc.dn_hi - arc.dn_lo;
        ensure!(uc + dc > 0, "empty arc passed to encode_cold_record_v3");
        ensure!(arc.y_pos < prev_y, "cold arcs must be strictly descending < x_pos");
        prev_y = arc.y_pos;
        if uc >= 15 || dc >= 15 {
            has_long_arc = true;
        }
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            ensure!(e.seg_len >= 1, "zero-segment cold up entry");
            tot_up_segs += usize::from(e.seg_len);
            if e.a >= 8 || e.b >= 8 {
                has_wide_ports = true;
            }
        }
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            ensure!(e.seg_len >= 1, "zero-segment cold down entry");
            tot_dn_segs += usize::from(e.seg_len);
            if e.a >= 8 || e.b >= 8 {
                has_wide_ports = true;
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

    // Header (+0..+6 + optional)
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

    let mut stats = V3EncodeStats::default();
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
                push_long_arc_ext(out, uc)?;
                stats.long_arcs += 1;
            }
            if dc >= 15 {
                push_long_arc_ext(out, dc)?;
                stats.long_arcs += 1;
            }
        }
    }
    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            out.push(pack_v3_port(e.a, e.b, e.seg_len > 1));
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            out.push(pack_v3_port(e.a, e.b, e.seg_len > 1));
        }
    }
    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            if e.seg_len > 1 {
                push_seg_len_multi(out, e.seg_len);
            }
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            if e.seg_len > 1 {
                push_seg_len_multi(out, e.seg_len);
            }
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
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&up_segs[s0..s1]));
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&dn_segs[s0..s1]));
        }
    }
    if has_loops {
        for l in loops {
            ensure!(l.seg_len >= 1, "zero-segment cold loop entry");
            push_compact_pq(out, l.p, l.q);
            push_loop_seg_len(out, l.seg_len);
            let s0 = l.seg_start as usize;
            let s1 = s0 + usize::from(l.seg_len);
            out.extend_from_slice(bytemuck::cast_slice(&loop_segs[s0..s1]));
        }
    }

    // UNPACK-ONLY PAYLOAD (strictly after climb payload)
    let tot_segs = tot_up_segs + tot_dn_segs;
    let sc_bytes = tot_segs.div_ceil(8);
    let sc_start = out.len();
    out.resize(sc_start + sc_bytes, 0);
    let mut bit_i = 0usize;
    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &up_mids[s0..s1] {
                if mid != NONE {
                    ensure!(mid > x_pos, "cold up witness mid={mid} <= x_pos={x_pos}");
                    out[sc_start + (bit_i >> 3)] |= 1u8 << (bit_i & 7);
                }
                bit_i += 1;
            }
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &dn_mids[s0..s1] {
                if mid != NONE {
                    ensure!(mid > x_pos, "cold down witness mid={mid} <= x_pos={x_pos}");
                    out[sc_start + (bit_i >> 3)] |= 1u8 << (bit_i & 7);
                }
                bit_i += 1;
            }
        }
    }
    debug_assert_eq!(bit_i, tot_segs);

    for arc in arcs_desc {
        for e in &up_entries[arc.up_lo..arc.up_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &up_mids[s0..s1] {
                if mid != NONE {
                    push_uleb128(out, mid - x_pos);
                }
            }
        }
    }
    for arc in arcs_desc {
        for e in &dn_entries[arc.dn_lo..arc.dn_hi] {
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            for &mid in &dn_mids[s0..s1] {
                if mid != NONE {
                    push_uleb128(out, mid - x_pos);
                }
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

/// Reusable per-worker scratch translating Phase-2 rank-space parametric vertex
/// outputs directly into complete `SWTTCH03` hot/cold records.
#[derive(Default)]
pub(crate) struct V3EncodeScratch {
    arcs: Vec<V3ArcRange>,
    up_entries: Vec<V3EntryMeta>,
    up_segs: Vec<SegF32>,
    up_mids: Vec<u32>,
    dn_entries: Vec<V3EntryMeta>,
    dn_segs: Vec<SegF32>,
    dn_mids: Vec<u32>,
    t_raw_f32: Vec<f32>,
    loops: Vec<V3LoopSpan>,
    loop_segs: Vec<SegF32>,
    loop_wits_pos: Vec<u32>,
    pub(crate) rec_buf: Vec<u8>,
}

impl V3EncodeScratch {
    /// Clears per-vertex arc accumulation before scanning `du` neighbors of rank `x`.
    #[inline]
    pub(crate) fn begin_vertex(&mut self) {
        self.arcs.clear();
        self.up_entries.clear();
        self.up_segs.clear();
        self.up_mids.clear();
        self.dn_entries.clear();
        self.dn_segs.clear();
        self.dn_mids.clear();
    }

    /// Appends one live upward neighbor `u_rank > x` (called in strictly ascending `u_rank` order,
    /// which corresponds to strictly descending `y_pos < x_pos`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_live_arc(
        &mut self,
        y_pos: u32,
        kept_up_meta: &[super::spill::FlatEntryMeta],
        kept_up_segs: &[WitSegF32],
        kept_dn_meta: &[super::spill::FlatEntryMeta],
        kept_dn_segs: &[WitSegF32],
        rank_to_pos: &[u32],
    ) {
        let up_lo = self.up_entries.len();
        for e in kept_up_meta {
            let s_start = self.up_segs.len() as u32;
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            for s in &kept_up_segs[lo..hi] {
                self.up_segs.push(SegF32 { w0: s.w0, l: s.l });
                self.up_mids.push(if s.z == WIT_DIRECT { NONE } else { rank_to_pos[s.z as usize] });
            }
            self.up_entries.push(V3EntryMeta {
                a: e.a,
                b: e.b,
                seg_start: s_start,
                seg_len: e.seg_len,
            });
        }
        let up_hi = self.up_entries.len();

        let dn_lo = self.dn_entries.len();
        for e in kept_dn_meta {
            let s_start = self.dn_segs.len() as u32;
            let lo = e.seg_start as usize;
            let hi = lo + usize::from(e.seg_len);
            for s in &kept_dn_segs[lo..hi] {
                self.dn_segs.push(SegF32 { w0: s.w0, l: s.l });
                self.dn_mids.push(if s.z == WIT_DIRECT { NONE } else { rank_to_pos[s.z as usize] });
            }
            self.dn_entries.push(V3EntryMeta {
                a: e.a,
                b: e.b,
                seg_start: s_start,
                seg_len: e.seg_len,
            });
        }
        let dn_hi = self.dn_entries.len();

        if up_hi > up_lo || dn_hi > dn_lo {
            self.arcs.push(V3ArcRange {
                y_pos,
                up_lo,
                up_hi,
                dn_lo,
                dn_hi,
            });
        }
    }

    /// Finalizes the accumulated live arcs, `t_raw`, loops, and loop witnesses into `self.rec_buf`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_vertex(
        &mut self,
        x: u32,
        node_id: u32,
        deg: usize,
        parent_rank: u32,
        t_raw_f64: &[f64],
        loops: &ParamLoopStore,
        loop_wits: &[super::spill::ParamLoopExcursionWit],
        rank_to_pos: &[u32],
        hot_count: usize,
        mut dir_stats: VertexV3DirStats,
    ) -> Result<(u32, bool, VertexV3DirStats)> {
        let x_pos = rank_to_pos[x as usize];
        let is_hot = (x_pos as usize) < hot_count;
        let parent_pos = if parent_rank == NONE { NONE } else { rank_to_pos[parent_rank as usize] };

        self.loops.clear();
        self.loop_segs.clear();
        let loop_iter = loops.entries(x);
        let n_loop_e = loop_iter.len();
        if n_loop_e > 0 {
            dir_stats.loop_nodes = 1;
            dir_stats.loop_entries = n_loop_e as u64;
            for (p, q, sl) in loop_iter {
                let s_start = u32::try_from(self.loop_segs.len()).context("loop_segs exceeds u32::MAX")?;
                self.loop_segs.extend_from_slice(sl);
                let s_len = u16::try_from(sl.len()).context("loop segment count exceeds u16::MAX")?;
                self.loops.push(V3LoopSpan {
                    p,
                    q,
                    seg_start: s_start,
                    seg_len: s_len,
                });
            }
            dir_stats.loop_segments = self.loop_segs.len() as u64;
        }

        self.loop_wits_pos.clear();
        if !self.loops.is_empty() {
            for lw in loop_wits {
                if lw.z != WIT_DIRECT {
                    self.loop_wits_pos.push(rank_to_pos[lw.z as usize]);
                }
            }
            self.loop_wits_pos.sort_unstable();
            self.loop_wits_pos.dedup();
        }

        dir_stats.up_entries = self.up_entries.len() as u64;
        dir_stats.down_entries = self.dn_entries.len() as u64;
        dir_stats.up_segments = self.up_segs.len() as u64;
        dir_stats.down_segments = self.dn_segs.len() as u64;

        self.rec_buf.clear();
        let enc_stats = if is_hot {
            // `arcs` arrived in ascending `u_rank` => strictly descending `y_pos`.
            // Reverse to strictly ascending `y_pos` for binary-searchable hot records.
            self.arcs.reverse();
            self.t_raw_f32.clear();
            self.t_raw_f32.reserve(deg * deg);
            for &t in t_raw_f64 {
                let f = t as f32;
                self.t_raw_f32.push(if f == 0.0 { 0.0 } else { f });
            }
            encode_hot_record_v3(
                x_pos,
                node_id,
                deg,
                parent_pos,
                &self.t_raw_f32,
                &self.arcs,
                &self.up_entries,
                &self.up_segs,
                &self.up_mids,
                &self.dn_entries,
                &self.dn_segs,
                &self.dn_mids,
                &self.loops,
                &self.loop_segs,
                &self.loop_wits_pos,
                &mut self.rec_buf,
            )?
        } else {
            encode_cold_record_v3(
                x_pos,
                node_id,
                deg,
                parent_pos,
                &self.arcs,
                &self.up_entries,
                &self.up_segs,
                &self.up_mids,
                &self.dn_entries,
                &self.dn_segs,
                &self.dn_mids,
                &self.loops,
                &self.loop_segs,
                &self.loop_wits_pos,
                &mut self.rec_buf,
            )?
        };
        dir_stats.wide_ports = enc_stats.wide_ports;
        dir_stats.long_arcs = enc_stats.long_arcs;
        Ok((x_pos, is_hot, dir_stats))
    }
}

// ============================================================================
// Decoded Record Types & Strict Parsers (`validate_v3_deep` & Cold Unpack)
// ============================================================================

/// One decoded parametric arc entry (used by cold/hot witness collection).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V3DecodedEntry {
    pub a: u16,
    pub b: u16,
    pub seg_start: u32,
    pub seg_len: u16,
}

/// One decoded segment paired with its resolved witness `mid_pos` (`NONE` for `WIT_DIRECT`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct V3DecodedSeg {
    pub seg: SegF32,
    pub mid_pos: u32,
}

/// Strict zero-copy view over a complete 4-byte-aligned `SWTTCH03` **Hot Record**.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HotRecordV3<'a> {
    pub(crate) node_id: u32,
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) n_loops: usize,
    pub(crate) tot_up_entries: usize,
    pub(crate) tot_dn_entries: usize,
    pub(crate) tot_up_segs: usize,
    pub(crate) tot_dn_segs: usize,
    pub(crate) parent_pos: u32,
    pub(crate) t_raw: &'a [f32],
    pub(crate) up_head_pos: &'a [u32],
    pub(crate) up_segs: &'a [SegF32],
    pub(crate) down_segs: &'a [SegF32],
    pub(crate) loop_segs: &'a [SegF32],
    pub(crate) loop_meta: &'a [u8],
    pub(crate) arc_lens: &'a [u8],
    pub(crate) arc_long_ext: &'a [u8],
    pub(crate) up_ports: &'a [u8],
    pub(crate) down_ports: &'a [u8],
    pub(crate) up_seg_lens: &'a [u8],
    pub(crate) down_seg_lens: &'a [u8],
    pub(crate) wide_ports: &'a [u8],
    pub(crate) up_mids: &'a [u32],
    pub(crate) down_mids: &'a [u32],
    pub(crate) loop_wits: &'a [u32],
    pub(crate) consumed: usize,
}

impl<'a> HotRecordV3<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!((bytes.as_ptr() as usize & 3) == 0, "SWTTCH03 hot record slice is not 4-byte aligned");
        ensure!(bytes.len() >= 16, "truncated SWTTCH03 hot record header");

        let mut cur = 0usize;
        let node_id = read_u32(bytes, &mut cur)?;
        let flags_deg = read_u8(bytes, &mut cur)?;
        let live_up_u8 = read_u8(bytes, &mut cur)?;
        let n_loops_u8 = read_u8(bytes, &mut cur)?;
        let n_loop_wits_u8 = read_u8(bytes, &mut cur)?;
        let tot_up_e_u16 = read_u16(bytes, &mut cur)?;
        let tot_dn_e_u16 = read_u16(bytes, &mut cur)?;
        let tot_up_s_u16 = read_u16(bytes, &mut cur)?;
        let tot_dn_s_u16 = read_u16(bytes, &mut cur)?;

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
        let mut tot_up_entries = usize::from(tot_up_e_u16);
        let mut tot_dn_entries = usize::from(tot_dn_e_u16);
        let mut tot_up_segs = usize::from(tot_up_s_u16);
        let mut tot_dn_segs = usize::from(tot_dn_s_u16);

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
            if tot_up_entries == 65535 {
                tot_up_entries = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_up_entries >= 65535, "non-canonical hot tot_up_entries={tot_up_entries}");
                any_large = true;
            }
            if tot_dn_entries == 65535 {
                tot_dn_entries = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_dn_entries >= 65535, "non-canonical hot tot_dn_entries={tot_dn_entries}");
                any_large = true;
            }
            if tot_up_segs == 65535 {
                tot_up_segs = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_up_segs >= 65535, "non-canonical hot tot_up_segs={tot_up_segs}");
                any_large = true;
            }
            if tot_dn_segs == 65535 {
                tot_dn_segs = read_u32(bytes, &mut cur)? as usize;
                ensure!(tot_dn_segs >= 65535, "non-canonical hot tot_dn_segs={tot_dn_segs}");
                any_large = true;
            }
            ensure!(any_large, "FLAG_LARGE_COUNTS set without overflow sentinel in SWTTCH03 hot record");
            let pad = (4 - (cur & 3)) & 3;
            let pad_slice = take_bytes(bytes, &mut cur, pad)?;
            ensure!(pad_slice.iter().all(|&b| b == 0), "non-zero padding after SWTTCH03 hot large_ext");
        } else {
            ensure!(
                deg < 7
                    && live_up < 255
                    && n_loops < 255
                    && n_loop_wits < 255
                    && tot_up_entries < 65535
                    && tot_dn_entries < 65535
                    && tot_up_segs < 65535
                    && tot_dn_segs < 65535,
                "overflow count sentinel without FLAG_LARGE_COUNTS in SWTTCH03 hot record"
            );
        }

        ensure!(
            tot_up_segs >= tot_up_entries && tot_dn_segs >= tot_dn_entries,
            "SWTTCH03 hot segs < entries ({tot_up_segs}/{tot_up_entries}, {tot_dn_segs}/{tot_dn_entries})"
        );
        if has_loops {
            ensure!(n_loops > 0, "FLAG_HAS_LOOPS set with n_loops == 0 in hot record");
        } else {
            ensure!(n_loops == 0 && n_loop_wits == 0, "loop counts non-zero without FLAG_HAS_LOOPS in hot record");
        }

        let t_raw_len = deg.checked_mul(deg).context("deg * deg overflow")?;
        let t_raw = take_aligned_slice::<f32>(bytes, &mut cur, t_raw_len)?;
        let up_head_pos = take_aligned_slice::<u32>(bytes, &mut cur, live_up)?;
        let up_segs = take_aligned_slice::<SegF32>(bytes, &mut cur, tot_up_segs)?;
        let down_segs = take_aligned_slice::<SegF32>(bytes, &mut cur, tot_dn_segs)?;

        let parent_pos = if parent_inline {
            inline_parent
        } else if live_up > 0 {
            up_head_pos[live_up - 1]
        } else {
            NONE
        };

        let (loop_segs, loop_meta) = if has_loops {
            let tot_loop_segs = read_u32(bytes, &mut cur)? as usize;
            let ls = take_aligned_slice::<SegF32>(bytes, &mut cur, tot_loop_segs)?;
            let meta_start = cur;
            let mut sum_ls = 0usize;
            for _ in 0..n_loops {
                let pq = read_u8(bytes, &mut cur)?;
                if pq == LOOP_WIDE_ESCAPE {
                    let _ = take_bytes(bytes, &mut cur, 4)?;
                }
                let ns = read_loop_seg_len(bytes, &mut cur)?;
                sum_ls = sum_ls.checked_add(ns).context("loop seg sum overflow")?;
            }
            ensure!(
                sum_ls == tot_loop_segs,
                "hot loop_meta segment sum ({sum_ls}) != tot_loop_segs ({tot_loop_segs})"
            );
            (ls, &bytes[meta_start..cur])
        } else {
            (&[][..], &[][..])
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
            ensure!(saw, "FLAG_LONG_ARC set without nibble == 15 in SWTTCH03 hot record");
        }
        let arc_long_ext = &bytes[ext_start..cur];

        let up_ports = take_bytes(bytes, &mut cur, tot_up_entries)?;
        let down_ports = take_bytes(bytes, &mut cur, tot_dn_entries)?;

        let usl_start = cur;
        let mut sum_up_segs = 0usize;
        for &code in up_ports {
            if (code & PORT_MULTI_BIT) != 0 {
                let ns = read_seg_len_multi(bytes, &mut cur)?;
                sum_up_segs = sum_up_segs.checked_add(ns).context("up seg sum overflow")?;
            } else {
                sum_up_segs = sum_up_segs.checked_add(1).context("up seg sum overflow")?;
            }
        }
        ensure!(sum_up_segs == tot_up_segs, "hot up_seg_lens sum ({sum_up_segs}) != tot_up_segs ({tot_up_segs})");
        let up_seg_lens = &bytes[usl_start..cur];

        let dsl_start = cur;
        let mut sum_dn_segs = 0usize;
        for &code in down_ports {
            if (code & PORT_MULTI_BIT) != 0 {
                let ns = read_seg_len_multi(bytes, &mut cur)?;
                sum_dn_segs = sum_dn_segs.checked_add(ns).context("down seg sum overflow")?;
            } else {
                sum_dn_segs = sum_dn_segs.checked_add(1).context("down seg sum overflow")?;
            }
        }
        ensure!(
            sum_dn_segs == tot_dn_segs,
            "hot down_seg_lens sum ({sum_dn_segs}) != tot_dn_segs ({tot_dn_segs})"
        );
        let down_seg_lens = &bytes[dsl_start..cur];

        let wide_start = cur;
        if has_wide_ports {
            let n_wide = count_wide_ports(up_ports) + count_wide_ports(down_ports);
            ensure!(n_wide > 0, "FLAG_WIDE_PORTS set without wide port escape in SWTTCH03 hot record");
            let wide_byte_len = n_wide.checked_mul(4).context("wide_ports length overflow")?;
            let _ = take_bytes(bytes, &mut cur, wide_byte_len)?;
        }
        let wide_ports = &bytes[wide_start..cur];

        let mid_pad = (4 - (cur & 3)) & 3;
        let mid_pad_slice = take_bytes(bytes, &mut cur, mid_pad)?;
        ensure!(mid_pad_slice.iter().all(|&b| b == 0), "non-zero padding before SWTTCH03 hot mids");

        let up_mids = take_aligned_slice::<u32>(bytes, &mut cur, tot_up_segs)?;
        let down_mids = take_aligned_slice::<u32>(bytes, &mut cur, tot_dn_segs)?;
        let loop_wits = if has_loops {
            take_aligned_slice::<u32>(bytes, &mut cur, n_loop_wits)?
        } else {
            &[]
        };

        Ok(Self {
            node_id,
            flags_deg,
            deg,
            n_loops,
            tot_up_entries,
            tot_dn_entries,
            tot_up_segs,
            tot_dn_segs,
            parent_pos,
            t_raw,
            up_head_pos,
            up_segs,
            down_segs,
            loop_segs,
            loop_meta,
            arc_lens,
            arc_long_ext,
            up_ports,
            down_ports,
            up_seg_lens,
            down_seg_lens,
            wide_ports,
            up_mids,
            down_mids,
            loop_wits,
            consumed: cur,
        })
    }

    pub(crate) fn decode_arc_lens(&self, out: &mut Vec<(usize, usize)>) -> Result<(usize, usize)> {
        let mut ext_cur = 0usize;
        let (tot_up, tot_dn) = decode_arc_lens_v3(self.arc_lens, (self.flags_deg & FLAG_LONG_ARC) != 0, self.arc_long_ext, &mut ext_cur, out)?;
        ensure!(ext_cur == self.arc_long_ext.len(), "trailing bytes in hot arc_long_ext");
        ensure!(
            tot_up == self.tot_up_entries && tot_dn == self.tot_dn_entries,
            "hot arc_lens totals ({tot_up}, {tot_dn}) != header ({}, {})",
            self.tot_up_entries,
            self.tot_dn_entries
        );
        Ok((tot_up, tot_dn))
    }

    pub(crate) fn decode_entries(&self, up_out: &mut Vec<V3DecodedEntry>, dn_out: &mut Vec<V3DecodedEntry>) -> Result<()> {
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = 0usize;
        let mut saw_wide = false;
        let up_s = decode_entry_list_v3(self.up_ports, self.up_seg_lens, has_wide, self.wide_ports, &mut wide_cur, &mut saw_wide, up_out)?;
        let dn_s = decode_entry_list_v3(
            self.down_ports,
            self.down_seg_lens,
            has_wide,
            self.wide_ports,
            &mut wide_cur,
            &mut saw_wide,
            dn_out,
        )?;
        ensure!(!has_wide || saw_wide, "FLAG_WIDE_PORTS set without wide escape");
        ensure!(wide_cur == self.wide_ports.len(), "trailing bytes in hot wide_ports");
        ensure!(up_s == self.tot_up_segs && dn_s == self.tot_dn_segs, "hot seg total mismatch");
        Ok(())
    }

    pub(crate) fn decode_loops(&self, out: &mut Vec<V3LoopSpan>) -> Result<()> {
        out.clear();
        out.reserve(self.n_loops);
        let mut cur = 0usize;
        let mut seg_cur = 0usize;
        for _ in 0..self.n_loops {
            let (p, q) = read_compact_pq_opt(self.loop_meta, &mut cur).context("invalid hot loop_meta pq")?;
            let ns = read_loop_seg_len(self.loop_meta, &mut cur)?;
            out.push(V3LoopSpan {
                p,
                q,
                seg_start: seg_cur as u32,
                seg_len: u16::try_from(ns).context("loop seg_len exceeds u16::MAX")?,
            });
            seg_cur += ns;
        }
        ensure!(cur == self.loop_meta.len() && seg_cur == self.loop_segs.len(), "trailing hot loop_meta");
        Ok(())
    }
}

fn decode_arc_lens_v3(arc_lens: &[u8], has_long_arc: bool, ext_bytes: &[u8], ext_cur: &mut usize, out: &mut Vec<(usize, usize)>) -> Result<(usize, usize)> {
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

fn decode_entry_list_v3(
    ports: &[u8],
    seg_lens: &[u8],
    has_wide_ports: bool,
    wide_bytes: &[u8],
    wide_cur: &mut usize,
    saw_wide: &mut bool,
    out: &mut Vec<V3DecodedEntry>,
) -> Result<usize> {
    out.clear();
    out.reserve(ports.len());
    let mut sl_cur = 0usize;
    let mut seg_cur = 0usize;
    for &code in ports {
        let is_multi = (code & PORT_MULTI_BIT) != 0;
        let val = code & PORT_VALUE_MASK;
        let (a, b) = if val == PORT_WIDE_ESCAPE {
            ensure!(has_wide_ports, "wide port escape 0x7F without FLAG_WIDE_PORTS");
            *saw_wide = true;
            let a = read_u16(wide_bytes, wide_cur)?;
            let b = read_u16(wide_bytes, wide_cur)?;
            (a, b)
        } else {
            ensure!(val < 0x40, "invalid SWTTCH03 port code {code:#04x}");
            (u16::from(val >> 3), u16::from(val & 0x07))
        };
        let ns = if is_multi { read_seg_len_multi(seg_lens, &mut sl_cur)? } else { 1 };
        let ns_u16 = u16::try_from(ns).context("seg_len exceeds u16::MAX")?;
        out.push(V3DecodedEntry {
            a,
            b,
            seg_start: u32::try_from(seg_cur).context("seg_start exceeds u32::MAX")?,
            seg_len: ns_u16,
        });
        seg_cur = seg_cur.checked_add(ns).context("seg total overflow")?;
    }
    ensure!(sl_cur == seg_lens.len(), "trailing bytes in seg_lens");
    Ok(seg_cur)
}

/// Reusable decoded buffer for a full `SWTTCH03` **Cold Record** (`pos >= hot_count`),
/// including witnesses (for `validate_v3_deep` and cold shortcut unpacking).
#[derive(Default, Debug)]
pub struct ColdRecordDecodedV3 {
    pub node_id: u32,
    pub flags_deg: u8,
    pub deg: usize,
    pub parent_pos: u32,
    pub parent_inline: bool,
    pub up_head_pos: Vec<u32>,
    pub arc_lens: Vec<(usize, usize)>,
    pub up_entries: Vec<V3DecodedEntry>,
    pub dn_entries: Vec<V3DecodedEntry>,
    pub up_segs: Vec<SegF32>,
    pub dn_segs: Vec<SegF32>,
    pub up_mids: Vec<u32>,
    pub dn_mids: Vec<u32>,
    pub loops: Vec<V3LoopSpan>,
    pub loop_segs: Vec<SegF32>,
    pub loop_wits: Vec<u32>,
}

impl ColdRecordDecodedV3 {
    pub fn bytes(&self) -> usize {
        self.up_head_pos.capacity() * 4
            + self.arc_lens.capacity() * std::mem::size_of::<(usize, usize)>()
            + (self.up_entries.capacity() + self.dn_entries.capacity()) * std::mem::size_of::<V3DecodedEntry>()
            + (self.up_segs.capacity() + self.dn_segs.capacity() + self.loop_segs.capacity()) * std::mem::size_of::<SegF32>()
            + (self.up_mids.capacity() + self.dn_mids.capacity() + self.loop_wits.capacity()) * 4
            + self.loops.capacity() * std::mem::size_of::<V3LoopSpan>()
    }
}

/// Strictly decodes one byte-packed `SWTTCH03` **Cold Record** at position `x_pos`
/// into `out`, returning the exact number of bytes consumed.
pub fn decode_cold_record_v3(x_pos: u32, bytes: &[u8], out: &mut ColdRecordDecodedV3) -> Result<usize> {
    ensure!(bytes.len() >= 6, "truncated SWTTCH03 cold record header");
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
        ensure!(any_large, "FLAG_LARGE_COUNTS set without overflow sentinel in cold record");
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
    ensure!(live_up <= bytes.len().saturating_sub(cur), "truncated cold up_head_pos");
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
    let (tot_up_e, tot_dn_e) = decode_arc_lens_v3(arc_lens_raw, has_long_arc, bytes, &mut cur, &mut out.arc_lens)?;

    let up_ports = take_bytes(bytes, &mut cur, tot_up_e)?;
    let dn_ports = take_bytes(bytes, &mut cur, tot_dn_e)?;

    let usl_start = cur;
    for &code in up_ports {
        if (code & PORT_MULTI_BIT) != 0 {
            let _ = read_seg_len_multi(bytes, &mut cur)?;
        }
    }
    let up_seg_lens = &bytes[usl_start..cur];

    let dsl_start = cur;
    for &code in dn_ports {
        if (code & PORT_MULTI_BIT) != 0 {
            let _ = read_seg_len_multi(bytes, &mut cur)?;
        }
    }
    let dn_seg_lens = &bytes[dsl_start..cur];

    let wide_start = cur;
    if has_wide_ports {
        let n_wide = count_wide_ports(up_ports) + count_wide_ports(dn_ports);
        ensure!(n_wide > 0, "FLAG_WIDE_PORTS set without wide escape in cold record");
        let _ = take_bytes(bytes, &mut cur, n_wide.checked_mul(4).context("cold wide_ports overflow")?)?;
    }
    let wide_ports = &bytes[wide_start..cur];

    let mut wide_cur = 0usize;
    let mut saw_wide = false;
    let tot_up_s = decode_entry_list_v3(
        up_ports,
        up_seg_lens,
        has_wide_ports,
        wide_ports,
        &mut wide_cur,
        &mut saw_wide,
        &mut out.up_entries,
    )?;
    let tot_dn_s = decode_entry_list_v3(
        dn_ports,
        dn_seg_lens,
        has_wide_ports,
        wide_ports,
        &mut wide_cur,
        &mut saw_wide,
        &mut out.dn_entries,
    )?;
    ensure!(!has_wide_ports || saw_wide, "FLAG_WIDE_PORTS set without wide escape");
    ensure!(wide_cur == wide_ports.len(), "trailing cold wide_ports");

    let seg_bytes = tot_up_s
        .checked_add(tot_dn_s)
        .and_then(|s| s.checked_mul(8))
        .context("cold seg byte overflow")?;
    ensure!(cur.checked_add(seg_bytes).is_some_and(|end| end <= bytes.len()), "truncated cold segs");

    out.up_segs.clear();
    out.up_segs.reserve(tot_up_s);
    for _ in 0..tot_up_s {
        let w0 = read_f32(bytes, &mut cur)?;
        let l = read_f32(bytes, &mut cur)?;
        out.up_segs.push(SegF32 { w0, l });
    }
    out.dn_segs.clear();
    out.dn_segs.reserve(tot_dn_s);
    for _ in 0..tot_dn_s {
        let w0 = read_f32(bytes, &mut cur)?;
        let l = read_f32(bytes, &mut cur)?;
        out.dn_segs.push(SegF32 { w0, l });
    }

    out.loops.clear();
    out.loop_segs.clear();
    if has_loops {
        ensure!(n_loops.saturating_mul(2) <= bytes.len().saturating_sub(cur), "truncated cold loops");
        out.loops.reserve(n_loops);
        for _ in 0..n_loops {
            let (p, q) = read_compact_pq_opt(bytes, &mut cur).context("truncated cold loop pq")?;
            let ns = read_loop_seg_len(bytes, &mut cur)?;
            let lseg_bytes = ns.checked_mul(8).context("cold loop seg byte overflow")?;
            ensure!(cur.checked_add(lseg_bytes).is_some_and(|end| end <= bytes.len()), "truncated cold loop segs");
            let s_start = u32::try_from(out.loop_segs.len()).context("cold loop_segs exceeds u32::MAX")?;
            for _ in 0..ns {
                let w0 = read_f32(bytes, &mut cur)?;
                let l = read_f32(bytes, &mut cur)?;
                out.loop_segs.push(SegF32 { w0, l });
            }
            out.loops.push(V3LoopSpan {
                p,
                q,
                seg_start: s_start,
                seg_len: u16::try_from(ns).context("cold loop seg_len exceeds u16::MAX")?,
            });
        }
    }

    // UNPACK-ONLY PAYLOAD
    let tot_segs = tot_up_s.checked_add(tot_dn_s).context("cold tot_segs overflow")?;
    let sc_byte_len = tot_segs.div_ceil(8);
    let sc_bits = take_bytes(bytes, &mut cur, sc_byte_len)?;
    if sc_byte_len > 0 {
        let rem = tot_segs & 7;
        if rem != 0 {
            let valid_mask = (1u8 << rem) - 1;
            ensure!((sc_bits[sc_byte_len - 1] & !valid_mask) == 0, "non-zero trailing bits in cold sc_bits");
        }
    }

    out.up_mids.clear();
    out.up_mids.reserve(tot_up_s);
    for i in 0..tot_up_s {
        if (sc_bits[i >> 3] & (1u8 << (i & 7))) != 0 {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold up_mids_delta")?;
            ensure!(delta >= 1, "cold up witness delta must be >= 1");
            out.up_mids.push(x_pos.checked_add(delta).context("cold up witness z_pos overflow")?);
        } else {
            out.up_mids.push(NONE);
        }
    }
    out.dn_mids.clear();
    out.dn_mids.reserve(tot_dn_s);
    for j in 0..tot_dn_s {
        let bit_i = tot_up_s + j;
        if (sc_bits[bit_i >> 3] & (1u8 << (bit_i & 7))) != 0 {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold dn_mids_delta")?;
            ensure!(delta >= 1, "cold down witness delta must be >= 1");
            out.dn_mids.push(x_pos.checked_add(delta).context("cold down witness z_pos overflow")?);
        } else {
            out.dn_mids.push(NONE);
        }
    }

    out.loop_wits.clear();
    if has_loops {
        ensure!(n_loop_wits <= bytes.len().saturating_sub(cur), "truncated cold loop_wits");
        out.loop_wits.reserve(n_loop_wits);
        for _ in 0..n_loop_wits {
            let delta = decode_uleb128(bytes, &mut cur).context("invalid LEB128 in cold loop_wits_delta")?;
            ensure!(delta >= 1, "cold loop witness delta must be >= 1");
            out.loop_wits.push(x_pos.checked_add(delta).context("cold loop witness w_pos overflow")?);
        }
    }

    Ok(cur)
}

// ============================================================================
// Fast Zero-Copy Hot & Cold Runtime Views (Stage 3B Climb & Unpack)
// ============================================================================

/// Unpack-only tail of a 4-byte-aligned `SWTTCH03` Hot Record (`up_mids`, `down_mids`, `loop_wits`).
#[derive(Clone, Copy, Debug)]
pub struct HotUnpackTailV3<'a> {
    pub up_mids: &'a [u32],
    pub down_mids: &'a [u32],
    pub loop_wits: &'a [u32],
}

/// Zero-copy climb view over a 4-byte-aligned `SWTTCH03` **Hot Record**.
/// Never touches unpack-only witness pages (`up_mids`, `down_mids`, `loop_wits`).
#[derive(Clone, Copy)]
pub struct HotClimbViewV3<'a> {
    raw: &'a [u8],
    pub node_id: u32,
    pub flags_deg: u8,
    pub deg: usize,
    pub live_up: usize,
    pub n_loops: usize,
    pub n_loop_wits: usize,
    pub tot_up_entries: usize,
    pub tot_dn_entries: usize,
    pub tot_up_segs: usize,
    pub tot_dn_segs: usize,
    pub parent_pos: u32,
    pub t_raw: &'a [f32],
    pub up_head_pos: &'a [u32],
    pub up_segs: &'a [SegF32],
    pub down_segs: &'a [SegF32],
    pub loop_segs: &'a [SegF32],
    pub loop_meta: &'a [u8],
    pub arc_lens: &'a [u8],
    pub arc_long_ext: &'a [u8],
    pub up_ports: &'a [u8],
    pub down_ports: &'a [u8],
    pub up_seg_lens: &'a [u8],
    pub down_seg_lens: &'a [u8],
    pub wide_ports: &'a [u8],
    after_climb_off: usize,
}

impl<'a> HotClimbViewV3<'a> {
    #[inline]
    pub(crate) fn parse(x_pos: u32, n: u32, raw: &'a [u8]) -> Option<Self> {
        if (raw.as_ptr() as usize & 3) != 0 || raw.len() < 16 {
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
        let tot_up_e_u16 = u16::from_le_bytes([raw[8], raw[9]]);
        let tot_dn_e_u16 = u16::from_le_bytes([raw[10], raw[11]]);
        let tot_up_s_u16 = u16::from_le_bytes([raw[12], raw[13]]);
        let tot_dn_s_u16 = u16::from_le_bytes([raw[14], raw[15]]);

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 16usize;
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
        let mut tot_up_entries = usize::from(tot_up_e_u16);
        let mut tot_dn_entries = usize::from(tot_dn_e_u16);
        let mut tot_up_segs = usize::from(tot_up_s_u16);
        let mut tot_dn_segs = usize::from(tot_dn_s_u16);

        if large_counts {
            if deg == 7 {
                deg = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if live_up == 255 {
                live_up = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loops == 255 {
                n_loops = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loop_wits == 255 {
                n_loop_wits = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if tot_up_entries == 65535 {
                tot_up_entries = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_dn_entries == 65535 {
                tot_dn_entries = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_up_segs == 65535 {
                tot_up_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_dn_segs == 65535 {
                tot_dn_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            cur = (cur + 3) & !3;
        }
        if tot_up_segs < tot_up_entries || tot_dn_segs < tot_dn_entries {
            return None;
        }

        let t_raw_len = deg.checked_mul(deg)?;
        let t_raw_end = cur.checked_add(t_raw_len.checked_mul(4)?)?;
        let t_raw: &[f32] = if t_raw_len == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..t_raw_end)?).ok()?
        };
        cur = t_raw_end;

        let head_end = cur.checked_add(live_up.checked_mul(4)?)?;
        let up_head_pos: &[u32] = if live_up == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..head_end)?).ok()?
        };
        cur = head_end;

        let us_end = cur.checked_add(tot_up_segs.checked_mul(8)?)?;
        let up_segs: &[SegF32] = if tot_up_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..us_end)?).ok()?
        };
        cur = us_end;

        let ds_end = cur.checked_add(tot_dn_segs.checked_mul(8)?)?;
        let down_segs: &[SegF32] = if tot_dn_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..ds_end)?).ok()?
        };
        cur = ds_end;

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

        let (loop_segs, loop_meta) = if has_loops {
            let tot_ls = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
            cur += 4;
            let ls_end = cur.checked_add(tot_ls.checked_mul(8)?)?;
            let ls: &[SegF32] = if tot_ls == 0 {
                &[]
            } else {
                bytemuck::try_cast_slice(raw.get(cur..ls_end)?).ok()?
            };
            cur = ls_end;
            let meta_start = cur;
            let mut sum_ls = 0usize;
            for _ in 0..n_loops {
                let (p, q) = read_compact_pq_opt(raw, &mut cur)?;
                if usize::from(p) >= deg || usize::from(q) >= deg {
                    return None;
                }
                let ns = read_loop_seg_len_opt(raw, &mut cur)?;
                sum_ls = sum_ls.checked_add(ns)?;
            }
            if sum_ls != tot_ls {
                return None;
            }
            (ls, &raw[meta_start..cur])
        } else {
            (&[][..], &[][..])
        };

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
        if sum_up != tot_up_entries || sum_dn != tot_dn_entries {
            return None;
        }
        let arc_long_ext = &raw[ext_start..cur];

        let up_p_end = cur.checked_add(tot_up_entries)?;
        let up_ports = raw.get(cur..up_p_end)?;
        cur = up_p_end;

        let dn_p_end = cur.checked_add(tot_dn_entries)?;
        let down_ports = raw.get(cur..dn_p_end)?;
        cur = dn_p_end;

        let (up_seg_lens, check_up_s, _) = seg_lens_slice_and_sum(up_ports, raw.get(cur..)?)?;
        if check_up_s != tot_up_segs {
            return None;
        }
        cur += up_seg_lens.len();

        let (down_seg_lens, check_dn_s, _) = seg_lens_slice_and_sum(down_ports, raw.get(cur..)?)?;
        if check_dn_s != tot_dn_segs {
            return None;
        }
        cur += down_seg_lens.len();

        let wide_start = cur;
        if has_wide_ports {
            let n_wide = count_wide_ports(up_ports) + count_wide_ports(down_ports);
            cur = cur.checked_add(n_wide.checked_mul(4)?)?;
            if cur > raw.len() {
                return None;
            }
        }
        let wide_ports = &raw[wide_start..cur];
        let after_climb_off = cur;

        Some(Self {
            raw,
            node_id,
            flags_deg,
            deg,
            live_up,
            n_loops,
            n_loop_wits,
            tot_up_entries,
            tot_dn_entries,
            tot_up_segs,
            tot_dn_segs,
            parent_pos,
            t_raw,
            up_head_pos,
            up_segs,
            down_segs,
            loop_segs,
            loop_meta,
            arc_lens,
            arc_long_ext,
            up_ports,
            down_ports,
            up_seg_lens,
            down_seg_lens,
            wide_ports,
            after_climb_off,
        })
    }

    #[inline(always)]
    pub fn has_loops(&self) -> bool {
        (self.flags_deg & FLAG_HAS_LOOPS) != 0
    }

    #[inline(always)]
    pub fn is_fast(&self) -> bool {
        (self.flags_deg & (FLAG_LONG_ARC | FLAG_WIDE_PORTS)) == 0
    }

    /// Binary-searches `up_head_pos` (strictly ascending) for `target_pos`.
    #[inline]
    pub fn find_arc(&self, target_pos: u32) -> Option<usize> {
        self.up_head_pos.binary_search(&target_pos).ok()
    }

    /// Collects a `u16` bitmask of active `a` ports (`UP == true`) or `b` ports (`UP == false`).
    #[inline(always)]
    pub fn collect_port_mask<const UP: bool>(&self, full_mask: u16) -> u16 {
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
                let Some((a, b, _)) = decode_one_port_v3(code, self.wide_ports, &mut wide_cur) else {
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

    /// Evaluates the closed turn matrix `T^*_v(d)` into `out` (`len = deg * deg`).
    #[inline]
    pub fn eval_loop_matrix_at(&self, d: f32, out: &mut Vec<f32>) {
        out.clear();
        out.extend_from_slice(self.t_raw);
        if !self.has_loops() {
            return;
        }
        let deg = self.deg;
        let mut cur = 0usize;
        let mut seg_cur = 0usize;
        for _ in 0..self.n_loops {
            let Some((p, q)) = read_compact_pq_opt(self.loop_meta, &mut cur) else { break };
            let Some(ns) = read_loop_seg_len_opt(self.loop_meta, &mut cur) else { break };
            let sl = &self.loop_segs[seg_cur..seg_cur + ns];
            seg_cur += ns;
            let (w, _) = eval_entry_at(sl, d);
            let idx = usize::from(p) * deg + usize::from(q);
            if w < out[idx] {
                out[idx] = w;
            }
        }
    }

    /// Like [`Self::eval_loop_matrix_at`], also setting `used_loop[p * deg + q] = true`
    /// whenever a strict lower-loop override beats `t_raw`.
    #[inline]
    pub fn eval_loop_matrix_with_flags_at(&self, d: f32, out: &mut Vec<f32>, used_loop: &mut Vec<bool>) {
        out.clear();
        out.extend_from_slice(self.t_raw);
        used_loop.clear();
        used_loop.resize(self.t_raw.len(), false);
        if !self.has_loops() {
            return;
        }
        let deg = self.deg;
        let mut cur = 0usize;
        let mut seg_cur = 0usize;
        for _ in 0..self.n_loops {
            let Some((p, q)) = read_compact_pq_opt(self.loop_meta, &mut cur) else { break };
            let Some(ns) = read_loop_seg_len_opt(self.loop_meta, &mut cur) else { break };
            let sl = &self.loop_segs[seg_cur..seg_cur + ns];
            seg_cur += ns;
            let (w, _) = eval_entry_at(sl, d);
            let idx = usize::from(p) * deg + usize::from(q);
            if w < out[idx] {
                out[idx] = w;
                used_loop[idx] = true;
            }
        }
    }

    /// Finds the parametric override segment slice for `(target_p, target_q)` if present.
    #[inline]
    pub fn find_loop_segs(&self, target_p: u16, target_q: u16) -> Option<&'a [SegF32]> {
        if !self.has_loops() {
            return None;
        }
        let target = (target_p, target_q);
        let mut cur = 0usize;
        let mut seg_cur = 0usize;
        for _ in 0..self.n_loops {
            let (p, q) = read_compact_pq_opt(self.loop_meta, &mut cur)?;
            let ns = read_loop_seg_len_opt(self.loop_meta, &mut cur)?;
            let key = (p, q);
            if key == target {
                return self.loop_segs.get(seg_cur..seg_cur + ns);
            }
            if key > target {
                return None;
            }
            seg_cur += ns;
        }
        None
    }

    /// Computes `(entry_off, entry_cnt)` for arc `arc_idx` in `up` or `down`.
    #[inline]
    pub fn arc_entry_range(&self, arc_idx: usize, upward: bool) -> Option<(usize, usize)> {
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
                let mut o = if upward { self.tot_up_entries } else { self.tot_dn_entries };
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

    /// Lazily resolves the unpack-only tail (`up_mids`, `down_mids`, `loop_wits`).
    #[inline]
    pub fn unpack_tail(&self) -> Option<HotUnpackTailV3<'a>> {
        let mut cur = (self.after_climb_off + 3) & !3;
        let um_end = cur.checked_add(self.tot_up_segs.checked_mul(4)?)?;
        let up_mids: &[u32] = if self.tot_up_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(self.raw.get(cur..um_end)?).ok()?
        };
        cur = um_end;

        let dm_end = cur.checked_add(self.tot_dn_segs.checked_mul(4)?)?;
        let down_mids: &[u32] = if self.tot_dn_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(self.raw.get(cur..dm_end)?).ok()?
        };
        cur = dm_end;

        let loop_wits: &[u32] = if self.has_loops() && self.n_loop_wits > 0 {
            let lw_end = cur.checked_add(self.n_loop_wits.checked_mul(4)?)?;
            bytemuck::try_cast_slice(self.raw.get(cur..lw_end)?).ok()?
        } else {
            &[]
        };

        Some(HotUnpackTailV3 { up_mids, down_mids, loop_wits })
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs evaluating each entry at `d`,
    /// calling `on_entry(&mut state, a, b, best_w_f32, best_seg_in_entry, best_seg_flat_idx)`.
    #[inline(always)]
    pub fn scan_arcs_at<const UP: bool, S, E>(
        &self,
        d: f32,
        init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, f32, usize, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        self.scan_arcs_raw::<UP, S, E>(init_arc, |state, a, b, segs, seg_base| {
            let (w, best_rel) = eval_entry_at(segs, d);
            on_entry(state, a, b, w, best_rel, seg_base + best_rel)
        })
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs exposing each entry's
    /// zero-copy `segs: &'a [SegF32]` slice and its starting flat segment index `seg_base`
    /// (supports both single-`d` climbs and multi-rung batch climbs).
    #[inline(always)]
    pub fn scan_arcs_raw<const UP: bool, S, E>(
        &self,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, &'a [SegF32], usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let (ports, seg_lens, segs) = if UP {
            (self.up_ports, self.up_seg_lens, self.up_segs)
        } else {
            (self.down_ports, self.down_seg_lens, self.down_segs)
        };
        let mut sl_cur = 0usize;
        let mut seg_cur = 0usize;

        if self.is_fast() {
            let mut e_idx = 0usize;
            for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
                let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                if cnt == 0 {
                    continue;
                }
                let Some(mut state) = init_arc(y_pos) else {
                    for &code in &ports[e_idx..e_idx + cnt] {
                        if (code & PORT_MULTI_BIT) != 0 {
                            let Some(ns) = read_seg_len_multi_opt(seg_lens, &mut sl_cur) else {
                                return Ok(());
                            };
                            seg_cur += ns;
                        } else {
                            seg_cur += 1;
                        }
                    }
                    e_idx += cnt;
                    continue;
                };
                for i in 0..cnt {
                    let code = ports[e_idx + i];
                    let val = code & PORT_VALUE_MASK;
                    if val >= 0x40 {
                        return Ok(());
                    }
                    let ns = if (code & PORT_MULTI_BIT) != 0 {
                        let Some(ns) = read_seg_len_multi_opt(seg_lens, &mut sl_cur) else {
                            return Ok(());
                        };
                        ns
                    } else {
                        1
                    };
                    let seg_slice = &segs[seg_cur..seg_cur + ns];
                    on_entry(&mut state, usize::from(val >> 3), usize::from(val & 0x07), seg_slice, seg_cur)?;
                    seg_cur += ns;
                }
                e_idx += cnt;
            }
            return Ok(());
        }

        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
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
                for &code in &ports[e_idx..e_idx + cnt] {
                    if (code & PORT_MULTI_BIT) != 0 {
                        let Some(ns) = read_seg_len_multi_opt(seg_lens, &mut sl_cur) else {
                            return Ok(());
                        };
                        seg_cur += ns;
                    } else {
                        seg_cur += 1;
                    }
                }
                e_idx += cnt;
                continue;
            };
            for i in 0..cnt {
                let code = ports[e_idx + i];
                let Some((a, b, is_multi)) = decode_one_port_v3(code, self.wide_ports, &mut wide_cur) else {
                    return Ok(());
                };
                let ns = if is_multi {
                    let Some(ns) = read_seg_len_multi_opt(seg_lens, &mut sl_cur) else {
                        return Ok(());
                    };
                    ns
                } else {
                    1
                };
                let seg_slice = &segs[seg_cur..seg_cur + ns];
                on_entry(&mut state, a as usize, b as usize, seg_slice, seg_cur)?;
                seg_cur += ns;
            }
            e_idx += cnt;
        }
        Ok(())
    }

    /// Collects all entries & segments (with resolved `mid_pos`) on `arc_idx` for unpacking.
    pub fn collect_arc_entries(
        &self,
        tail: &HotUnpackTailV3<'_>,
        arc_idx: usize,
        upward: bool,
        out_entries: &mut Vec<V3DecodedEntry>,
        out_segs: &mut Vec<V3DecodedSeg>,
    ) -> Option<()> {
        out_entries.clear();
        out_segs.clear();
        let (entry_off, entry_cnt) = self.arc_entry_range(arc_idx, upward)?;
        let (ports, seg_lens, segs, mids) = if upward {
            (self.up_ports, self.up_seg_lens, self.up_segs, tail.up_mids)
        } else {
            (self.down_ports, self.down_seg_lens, self.down_segs, tail.down_mids)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = if has_wide {
            let before = if upward {
                count_wide_ports(&self.up_ports[..entry_off])
            } else {
                count_wide_ports(self.up_ports) + count_wide_ports(&self.down_ports[..entry_off])
            };
            before * 4
        } else {
            0
        };
        let (mut sl_cur, mut seg_cur) = advance_seg_cursor(&ports[..entry_off], seg_lens)?;
        out_entries.reserve(entry_cnt);
        for i in 0..entry_cnt {
            let (a, b, is_multi) = decode_one_port_v3(ports[entry_off + i], self.wide_ports, &mut wide_cur)?;
            let ns = if is_multi { read_seg_len_multi_opt(seg_lens, &mut sl_cur)? } else { 1 };
            let s_start = out_segs.len() as u32;
            for k in 0..ns {
                out_segs.push(V3DecodedSeg {
                    seg: *segs.get(seg_cur + k)?,
                    mid_pos: *mids.get(seg_cur + k)?,
                });
            }
            out_entries.push(V3DecodedEntry {
                a,
                b,
                seg_start: s_start,
                seg_len: u16::try_from(ns).ok()?,
            });
            seg_cur += ns;
        }
        Some(())
    }

    /// Collects all `(other_port, seg, mid_pos)` triples on `arc_idx` matching
    /// `ea == port_target` (`MATCH_A == true`, downward `u -> z`) or
    /// `eb == port_target` (`MATCH_A == false`, upward `z -> v`).
    #[inline]
    pub fn collect_witness_arc<const MATCH_A: bool>(
        &self,
        tail: &HotUnpackTailV3<'_>,
        arc_idx: usize,
        port_target: u16,
        out: &mut Vec<(u16, SegF32, u32)>,
    ) -> Option<()> {
        out.clear();
        let upward = !MATCH_A;
        let (entry_off, entry_cnt) = self.arc_entry_range(arc_idx, upward)?;
        let (ports, seg_lens, segs, mids) = if upward {
            (self.up_ports, self.up_seg_lens, self.up_segs, tail.up_mids)
        } else {
            (self.down_ports, self.down_seg_lens, self.down_segs, tail.down_mids)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = if has_wide {
            let before = if upward {
                count_wide_ports(&self.up_ports[..entry_off])
            } else {
                count_wide_ports(self.up_ports) + count_wide_ports(&self.down_ports[..entry_off])
            };
            before * 4
        } else {
            0
        };
        let (mut sl_cur, mut seg_cur) = advance_seg_cursor(&ports[..entry_off], seg_lens)?;
        for i in 0..entry_cnt {
            let (ea, eb, is_multi) = decode_one_port_v3(ports[entry_off + i], self.wide_ports, &mut wide_cur)?;
            let ns = if is_multi { read_seg_len_multi_opt(seg_lens, &mut sl_cur)? } else { 1 };
            let matched = if MATCH_A { ea == port_target } else { eb == port_target };
            if matched {
                let other = if MATCH_A { eb } else { ea };
                for k in 0..ns {
                    out.push((other, *segs.get(seg_cur + k)?, *mids.get(seg_cur + k)?));
                }
            }
            seg_cur += ns;
        }
        Some(())
    }
}

/// Lightweight `O(1)` climb view over a 4-byte-aligned `SWTTCH03` **Hot Record**.
///
/// Unlike [`HotClimbViewV3`], `parse` performs zero loops over `up_head_pos`,
/// `arc_lens` (when `!FLAG_LONG_ARC`), `up_ports`, `down_ports`, or `wide_ports`,
/// lazily resolving only the requested direction's `seg_lens` via 8-byte SWAR
/// when scanning arcs. All accesses remain bounds-checked and panic-free on
/// unverified files.
#[derive(Clone, Copy)]
pub(crate) struct HotClimbFastV3<'a> {
    x_pos: u32,
    raw: &'a [u8],
    pub(crate) flags_deg: u8,
    pub(crate) deg: usize,
    pub(crate) n_loops: usize,
    pub(crate) tot_up_entries: usize,
    pub(crate) tot_dn_entries: usize,
    pub(crate) tot_up_segs: usize,
    pub(crate) tot_dn_segs: usize,
    pub(crate) parent_pos: u32,
    pub(crate) t_raw: &'a [f32],
    pub(crate) up_head_pos: &'a [u32],
    pub(crate) up_segs: &'a [SegF32],
    pub(crate) down_segs: &'a [SegF32],
    pub(crate) loop_segs: &'a [SegF32],
    pub(crate) loop_meta: &'a [u8],
    pub(crate) arc_lens: &'a [u8],
    pub(crate) arc_long_ext: &'a [u8],
    pub(crate) up_ports: &'a [u8],
    pub(crate) down_ports: &'a [u8],
    after_ports_off: usize,
}

type DynArcEntryCb<'c, S, E> = &'c mut dyn FnMut(&mut S, usize, usize, f32, usize, usize) -> Result<(), E>;

/// Sink trait for [`HotClimbFastV3::scan_arcs_relax`] allowing concrete callers
/// to annotate `on_relax` with `#[inline(always)]` so the fast loop inlines it
/// even when the cold fallback uses dynamic dispatch (`&mut dyn RelaxSink`).
pub(crate) trait RelaxSink<S, E> {
    #[allow(clippy::too_many_arguments)]
    fn on_relax(&mut self, slot: &mut Option<S>, y_pos: u32, a: usize, b: usize, w: f32, cand: f32, seg_rel: usize) -> Result<(), E>;
}

/// Closure adapter for [`RelaxSink`].
pub(crate) struct FnRelaxSink<F>(pub(crate) F);

impl<S, E, F> RelaxSink<S, E> for FnRelaxSink<F>
where
    F: FnMut(&mut Option<S>, u32, usize, usize, f32, f32, usize) -> Result<(), E>,
{
    #[inline(always)]
    fn on_relax(&mut self, slot: &mut Option<S>, y_pos: u32, a: usize, b: usize, w: f32, cand: f32, seg_rel: usize) -> Result<(), E> {
        (self.0)(slot, y_pos, a, b, w, cand, seg_rel)
    }
}

impl<'a> HotClimbFastV3<'a> {
    #[inline]
    pub(crate) fn parse(x_pos: u32, n: u32, raw: &'a [u8]) -> Option<Self> {
        if (raw.as_ptr() as usize & 3) != 0 || raw.len() < 16 {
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
        let tot_up_e_u16 = u16::from_le_bytes([raw[8], raw[9]]);
        let tot_dn_e_u16 = u16::from_le_bytes([raw[10], raw[11]]);
        let tot_up_s_u16 = u16::from_le_bytes([raw[12], raw[13]]);
        let tot_dn_s_u16 = u16::from_le_bytes([raw[14], raw[15]]);

        let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
        let has_loops = (flags_deg & FLAG_HAS_LOOPS) != 0;
        let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
        let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

        let mut cur = 16usize;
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
        let mut tot_up_entries = usize::from(tot_up_e_u16);
        let mut tot_dn_entries = usize::from(tot_dn_e_u16);
        let mut tot_up_segs = usize::from(tot_up_s_u16);
        let mut tot_dn_segs = usize::from(tot_dn_s_u16);

        if large_counts {
            if deg == 7 {
                deg = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if live_up == 255 {
                live_up = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loops == 255 {
                n_loops = usize::from(u16::from_le_bytes(raw.get(cur..cur + 2)?.try_into().unwrap()));
                cur += 2;
            }
            if n_loop_wits_u8 == 255 {
                cur += 2;
            }
            if tot_up_entries == 65535 {
                tot_up_entries = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_dn_entries == 65535 {
                tot_dn_entries = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_up_segs == 65535 {
                tot_up_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            if tot_dn_segs == 65535 {
                tot_dn_segs = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
                cur += 4;
            }
            cur = (cur + 3) & !3;
        }
        if tot_up_segs < tot_up_entries || tot_dn_segs < tot_dn_entries {
            return None;
        }

        let t_raw_len = deg.checked_mul(deg)?;
        let t_raw_end = cur.checked_add(t_raw_len.checked_mul(4)?)?;
        let t_raw: &[f32] = if t_raw_len == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..t_raw_end)?).ok()?
        };
        cur = t_raw_end;

        let head_end = cur.checked_add(live_up.checked_mul(4)?)?;
        let up_head_pos: &[u32] = if live_up == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..head_end)?).ok()?
        };
        cur = head_end;

        let us_end = cur.checked_add(tot_up_segs.checked_mul(8)?)?;
        let up_segs: &[SegF32] = if tot_up_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..us_end)?).ok()?
        };
        cur = us_end;

        let ds_end = cur.checked_add(tot_dn_segs.checked_mul(8)?)?;
        let down_segs: &[SegF32] = if tot_dn_segs == 0 {
            &[]
        } else {
            bytemuck::try_cast_slice(raw.get(cur..ds_end)?).ok()?
        };
        cur = ds_end;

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
        if live_up > 0 && up_head_pos[live_up - 1] >= x_pos {
            return None;
        }

        let (loop_segs, loop_meta) = if has_loops {
            let tot_ls = u32::from_le_bytes(raw.get(cur..cur + 4)?.try_into().unwrap()) as usize;
            cur += 4;
            let ls_end = cur.checked_add(tot_ls.checked_mul(8)?)?;
            let ls: &[SegF32] = if tot_ls == 0 {
                &[]
            } else {
                bytemuck::try_cast_slice(raw.get(cur..ls_end)?).ok()?
            };
            cur = ls_end;
            let meta_start = cur;
            for _ in 0..n_loops {
                let _ = read_compact_pq_opt(raw, &mut cur)?;
                let _ = read_loop_seg_len_opt(raw, &mut cur)?;
            }
            (ls, &raw[meta_start..cur])
        } else {
            (&[][..], &[][..])
        };

        let al_end = cur.checked_add(live_up)?;
        let arc_lens = raw.get(cur..al_end)?;
        cur = al_end;

        let arc_long_ext = if !has_long_arc {
            &[][..]
        } else {
            let ext_start = cur;
            for &b in arc_lens {
                if (b & 0x0F) == 15 {
                    let _ = read_long_arc_ext_opt(raw, &mut cur)?;
                }
                if (b >> 4) == 15 {
                    let _ = read_long_arc_ext_opt(raw, &mut cur)?;
                }
            }
            &raw[ext_start..cur]
        };

        let up_p_end = cur.checked_add(tot_up_entries)?;
        let up_ports = raw.get(cur..up_p_end)?;
        cur = up_p_end;

        let dn_p_end = cur.checked_add(tot_dn_entries)?;
        let down_ports = raw.get(cur..dn_p_end)?;
        cur = dn_p_end;

        Some(Self {
            x_pos,
            raw,
            flags_deg,
            deg,
            n_loops,
            tot_up_entries,
            tot_dn_entries,
            tot_up_segs,
            tot_dn_segs,
            parent_pos,
            t_raw,
            up_head_pos,
            up_segs,
            down_segs,
            loop_segs,
            loop_meta,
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

    /// Evaluates the closed turn matrix `T^*_v(d)` into `out` (`len = deg * deg`),
    /// using `mode` endpoint fast-paths when `d == d_min` or `d == d_max`.
    #[inline]
    pub(crate) fn eval_loop_matrix_mode(&self, d: f32, mode: EvalMode, out: &mut Vec<f32>) -> bool {
        out.clear();
        out.extend_from_slice(self.t_raw);
        if !self.has_loops() {
            return true;
        }
        let deg = self.deg;
        let mut cur = 0usize;
        let mut seg_cur = 0usize;
        for _ in 0..self.n_loops {
            let Some((p, q)) = read_compact_pq_opt(self.loop_meta, &mut cur) else {
                return false;
            };
            let Some(ns) = read_loop_seg_len_opt(self.loop_meta, &mut cur) else {
                return false;
            };
            let Some(sl) = self.loop_segs.get(seg_cur..seg_cur + ns) else {
                return false;
            };
            seg_cur += ns;
            let (w, _) = eval_entry_mode(sl, d, mode);
            if w.is_nan() || w < 0.0 {
                return false;
            }
            let idx = usize::from(p) * deg + usize::from(q);
            let Some(cell) = out.get_mut(idx) else {
                return false;
            };
            if w < *cell {
                *cell = w;
            }
        }
        true
    }

    /// Resolves `(seg_lens, no_esc)` for the fast `!FLAG_WIDE_PORTS && !FLAG_LONG_ARC` path
    /// in direction `UP` (`true` = upward, `false` = downward).
    #[inline(always)]
    pub(crate) fn fast_dir_seg_lens<const UP: bool>(&self) -> Option<(&'a [u8], bool)> {
        if !self.is_fast() {
            return None;
        }
        let (sl, no_esc, _) = self.resolve_dir_seg_lens_and_wide::<UP>(false)?;
        Some((sl, no_esc))
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs and relaxes entries
    /// whose candidate cost `base_costs[sp] + w (+ prune) < limit` directly inside the
    /// hot loop before invoking `on_relax`, eliminating out-of-line callback overhead on
    /// the ~85% of entries pruned by `limit` and hoisting `EvalMode::DMin` out of the
    /// inner entry loop.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_arcs_relax<const UP: bool, const HAS_PRUNE: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        min_y_pos: u32,
        base_costs: &[f32],
        prune: f32,
        limit: f32,
        active_mask: u64,
        corrupt: impl Fn() -> E,
        sink: &mut impl RelaxSink<S, E>,
    ) -> Result<(), E> {
        static ONE_SEG_SENTINEL: [u8; 1] = [1];
        let (ports, segs) = if UP {
            (self.up_ports, self.up_segs)
        } else {
            (self.down_ports, self.down_segs)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let Some((seg_lens, no_esc, wide_ports)) = self.resolve_dir_seg_lens_and_wide::<UP>(has_wide) else {
            return Err(corrupt());
        };
        let base_len = base_costs.len();

        if self.is_fast() && no_esc {
            let sl_len = seg_lens.len();
            let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
            let sl_last = sl_slice.len() - 1;
            let mut sl_cur = 0usize;
            let mut seg_cur = 0usize;
            let mut e_idx = 0usize;
            let mut skip_start = 0usize;
            let mut skip_cnt = 0usize;

            if mode == EvalMode::DMin {
                for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
                    let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                    if cnt == 0 {
                        continue;
                    }
                    if y_pos >= self.x_pos {
                        return Err(corrupt());
                    }
                    let next_e = e_idx + cnt;
                    if next_e > ports.len() {
                        return Err(corrupt());
                    }
                    if y_pos < min_y_pos {
                        if sl_len == 0 {
                            seg_cur += cnt;
                        } else {
                            if skip_cnt == 0 {
                                skip_start = e_idx;
                            }
                            skip_cnt += cnt;
                        }
                        e_idx = next_e;
                        continue;
                    }
                    if skip_cnt > 0 {
                        if !skip_ports_from_rest(&ports[skip_start..skip_start + skip_cnt], seg_lens, &mut sl_cur, &mut seg_cur) {
                            return Err(corrupt());
                        }
                        skip_cnt = 0;
                    }
                    let mut arc_state: Option<S> = None;
                    for &code in &ports[e_idx..next_e] {
                        let multi = usize::from(code >> 7);
                        let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                        let ns = if multi != 0 { sl_byte } else { 1 };
                        sl_cur += multi;
                        let seg_start = seg_cur;
                        seg_cur += ns;
                        if seg_cur > segs.len() {
                            return Err(corrupt());
                        }
                        let val = code & PORT_VALUE_MASK;
                        if val >= 0x40 {
                            return Err(corrupt());
                        }
                        let a = usize::from(val >> 3);
                        let b = usize::from(val & 0x07);
                        let sp = if UP { a } else { b };
                        if sp >= base_len {
                            return Err(corrupt());
                        }
                        let w = segs[seg_start].eval_f32(d);
                        if !is_nonneg_finite(w) {
                            return Err(corrupt());
                        }
                        let cand = if UP { base_costs[a] + w } else { w + base_costs[b] };
                        if (if HAS_PRUNE { cand + prune } else { cand }) < limit {
                            sink.on_relax(&mut arc_state, y_pos, a, b, w, cand, 0)?;
                        }
                    }
                    if sl_cur > sl_len {
                        return Err(corrupt());
                    }
                    e_idx = next_e;
                }
            } else {
                for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
                    let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                    if cnt == 0 {
                        continue;
                    }
                    if y_pos >= self.x_pos {
                        return Err(corrupt());
                    }
                    let next_e = e_idx + cnt;
                    if next_e > ports.len() {
                        return Err(corrupt());
                    }
                    if y_pos < min_y_pos {
                        if sl_len == 0 {
                            seg_cur += cnt;
                        } else {
                            if skip_cnt == 0 {
                                skip_start = e_idx;
                            }
                            skip_cnt += cnt;
                        }
                        e_idx = next_e;
                        continue;
                    }
                    if skip_cnt > 0 {
                        if !skip_ports_from_rest(&ports[skip_start..skip_start + skip_cnt], seg_lens, &mut sl_cur, &mut seg_cur) {
                            return Err(corrupt());
                        }
                        skip_cnt = 0;
                    }
                    let mut arc_state: Option<S> = None;
                    for &code in &ports[e_idx..next_e] {
                        let multi = usize::from(code >> 7);
                        let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                        let ns = if multi != 0 { sl_byte } else { 1 };
                        sl_cur += multi;
                        let seg_start = seg_cur;
                        seg_cur += ns;
                        if seg_cur > segs.len() {
                            return Err(corrupt());
                        }
                        let val = code & PORT_VALUE_MASK;
                        if val >= 0x40 {
                            return Err(corrupt());
                        }
                        let a = usize::from(val >> 3);
                        let b = usize::from(val & 0x07);
                        let sp = if UP { a } else { b };
                        if sp >= base_len {
                            return Err(corrupt());
                        }
                        let (w, best_rel) = if mode == EvalMode::DMax {
                            let rel = ns - 1;
                            (segs[seg_start + rel].eval_f32(d), rel)
                        } else if ns == 1 {
                            (segs[seg_start].eval_f32(d), 0)
                        } else {
                            if (active_mask & (1u64 << sp)) == 0 {
                                continue;
                            }
                            eval_entry_multi_outline(&segs[seg_start..seg_cur], d)
                        };
                        if !is_nonneg_finite(w) {
                            return Err(corrupt());
                        }
                        let cand = if UP { base_costs[a] + w } else { w + base_costs[b] };
                        if (if HAS_PRUNE { cand + prune } else { cand }) < limit {
                            sink.on_relax(&mut arc_state, y_pos, a, b, w, cand, best_rel)?;
                        }
                    }
                    if sl_cur > sl_len {
                        return Err(corrupt());
                    }
                    e_idx = next_e;
                }
            }
            return Ok(());
        }

        self.scan_arcs_relax_slow::<UP, HAS_PRUNE, S, E>(d, mode, min_y_pos, base_costs, prune, limit, active_mask, seg_lens, wide_ports, &corrupt, sink)
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn scan_arcs_relax_slow<const UP: bool, const HAS_PRUNE: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        min_y_pos: u32,
        base_costs: &[f32],
        prune: f32,
        limit: f32,
        active_mask: u64,
        seg_lens: &[u8],
        wide_ports: &[u8],
        corrupt: &dyn Fn() -> E,
        sink: &mut dyn RelaxSink<S, E>,
    ) -> Result<(), E> {
        let (ports, segs) = if UP {
            (self.up_ports, self.up_segs)
        } else {
            (self.down_ports, self.down_segs)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let mut wide_cur = if has_wide && !UP { count_wide_ports(self.up_ports) * 4 } else { 0 };
        let mut ext_cur = 0usize;
        let mut sl_cur = 0usize;
        let mut seg_cur = 0usize;
        let mut e_idx = 0usize;
        let base_len = base_costs.len();

        for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
            let uc = if has_long && (b_len & 0x0F) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).ok_or_else(corrupt)?
            } else {
                usize::from(b_len & 0x0F)
            };
            let dc = if has_long && (b_len >> 4) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).ok_or_else(corrupt)?
            } else {
                usize::from(b_len >> 4)
            };
            let cnt = if UP { uc } else { dc };
            if cnt == 0 {
                continue;
            }
            if y_pos >= self.x_pos {
                return Err(corrupt());
            }
            let next_e = e_idx.checked_add(cnt).ok_or_else(corrupt)?;
            if next_e > ports.len() {
                return Err(corrupt());
            }
            if y_pos < min_y_pos {
                if has_wide {
                    wide_cur += count_wide_ports(&ports[e_idx..next_e]) * 4;
                }
                for &code in &ports[e_idx..next_e] {
                    if (code & PORT_MULTI_BIT) != 0 {
                        let ns = read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?;
                        seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                    } else {
                        seg_cur = seg_cur.checked_add(1).ok_or_else(corrupt)?;
                    }
                }
                e_idx = next_e;
                continue;
            }
            let mut arc_state: Option<S> = None;
            for &code in &ports[e_idx..next_e] {
                let (a, b, is_multi) = decode_one_port_v3(code, wide_ports, &mut wide_cur).ok_or_else(corrupt)?;
                let ns = if is_multi {
                    read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?
                } else {
                    1
                };
                let seg_start = seg_cur;
                seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                if seg_cur > segs.len() {
                    return Err(corrupt());
                }
                let a_u = usize::from(a);
                let b_u = usize::from(b);
                let sp = if UP { a_u } else { b_u };
                if sp >= base_len {
                    return Err(corrupt());
                }
                if mode == EvalMode::General && ns > 1 && sp < 64 && (active_mask & (1u64 << sp)) == 0 {
                    continue;
                }
                let (w, best_rel) = eval_entry_mode(&segs[seg_start..seg_cur], d, mode);
                if !is_nonneg_finite(w) {
                    return Err(corrupt());
                }
                let cand = if UP { base_costs[a_u] + w } else { w + base_costs[b_u] };
                if (if HAS_PRUNE { cand + prune } else { cand }) < limit {
                    sink.on_relax(&mut arc_state, y_pos, a_u, b_u, w, cand, best_rel)?;
                }
            }
            e_idx = next_e;
        }
        Ok(())
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs with endpoint
    /// fast-paths (`DMin`/`DMax`), branchless `CSEL` multi-segment decoding with
    /// zero `sl_cur` stack spills, pure-FP finiteness checks, and a single hot
    /// generic `on_entry` callsite (`scan_arcs_slow` uses dynamic dispatch).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_arcs_filtered<const UP: bool, const CHECK_MASK: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        active_mask: u64,
        corrupt: impl Fn() -> E,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, f32, usize, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        static ONE_SEG_SENTINEL: [u8; 1] = [1];
        let (ports, segs) = if UP {
            (self.up_ports, self.up_segs)
        } else {
            (self.down_ports, self.down_segs)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let Some((seg_lens, no_esc, wide_ports)) = self.resolve_dir_seg_lens_and_wide::<UP>(has_wide) else {
            return Err(corrupt());
        };

        if self.is_fast() && no_esc {
            let sl_len = seg_lens.len();
            let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
            let sl_last = sl_slice.len() - 1;
            let mut sl_cur = 0usize;
            let mut seg_cur = 0usize;
            let mut e_idx = 0usize;
            let mut skip_start = 0usize;
            let mut skip_cnt = 0usize;

            for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
                let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                if cnt == 0 {
                    continue;
                }
                if y_pos >= self.x_pos {
                    return Err(corrupt());
                }
                let next_e = e_idx + cnt;
                if next_e > ports.len() {
                    return Err(corrupt());
                }
                let Some(mut state) = init_arc(y_pos) else {
                    if sl_len == 0 {
                        seg_cur += cnt;
                    } else {
                        if skip_cnt == 0 {
                            skip_start = e_idx;
                        }
                        skip_cnt += cnt;
                    }
                    e_idx = next_e;
                    continue;
                };
                if skip_cnt > 0 {
                    if !skip_ports_from_rest(&ports[skip_start..skip_start + skip_cnt], seg_lens, &mut sl_cur, &mut seg_cur) {
                        return Err(corrupt());
                    }
                    skip_cnt = 0;
                }
                for &code in &ports[e_idx..next_e] {
                    let multi = usize::from(code >> 7);
                    let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                    let ns = if multi != 0 { sl_byte } else { 1 };
                    sl_cur += multi;
                    let seg_start = seg_cur;
                    seg_cur += ns;
                    if seg_cur > segs.len() {
                        return Err(corrupt());
                    }
                    let val = code & PORT_VALUE_MASK;
                    if val >= 0x40 {
                        return Err(corrupt());
                    }
                    let a = usize::from(val >> 3);
                    let b = usize::from(val & 0x07);
                    let (w, best_rel) = if mode == EvalMode::DMin {
                        (segs[seg_start].eval_f32(d), 0)
                    } else if mode == EvalMode::DMax {
                        let rel = ns - 1;
                        (segs[seg_start + rel].eval_f32(d), rel)
                    } else if ns == 1 {
                        (segs[seg_start].eval_f32(d), 0)
                    } else {
                        if CHECK_MASK {
                            let sp = if UP { a } else { b };
                            if (active_mask & (1u64 << sp)) == 0 {
                                continue;
                            }
                        }
                        eval_entry_multi_outline(&segs[seg_start..seg_cur], d)
                    };
                    if !is_nonneg_finite(w) {
                        return Err(corrupt());
                    }
                    on_entry(&mut state, a, b, w, best_rel, seg_start + best_rel)?;
                }
                if sl_cur > sl_len {
                    return Err(corrupt());
                }
                e_idx = next_e;
            }
            return Ok(());
        }

        self.scan_arcs_slow::<UP, CHECK_MASK, S, E>(d, mode, active_mask, seg_lens, wide_ports, &corrupt, &mut init_arc, &mut on_entry)
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn scan_arcs_slow<const UP: bool, const CHECK_MASK: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        active_mask: u64,
        seg_lens: &[u8],
        wide_ports: &[u8],
        corrupt: &dyn Fn() -> E,
        init_arc: &mut dyn FnMut(u32) -> Option<S>,
        on_entry: DynArcEntryCb<'_, S, E>,
    ) -> Result<(), E> {
        let (ports, segs) = if UP {
            (self.up_ports, self.up_segs)
        } else {
            (self.down_ports, self.down_segs)
        };
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let mut wide_cur = if has_wide && !UP { count_wide_ports(self.up_ports) * 4 } else { 0 };
        let mut ext_cur = 0usize;
        let mut sl_cur = 0usize;
        let mut seg_cur = 0usize;
        let mut e_idx = 0usize;

        for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens) {
            let uc = if has_long && (b_len & 0x0F) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).ok_or_else(corrupt)?
            } else {
                usize::from(b_len & 0x0F)
            };
            let dc = if has_long && (b_len >> 4) == 15 {
                read_long_arc_ext_opt(self.arc_long_ext, &mut ext_cur).ok_or_else(corrupt)?
            } else {
                usize::from(b_len >> 4)
            };
            let cnt = if UP { uc } else { dc };
            if cnt == 0 {
                continue;
            }
            if y_pos >= self.x_pos {
                return Err(corrupt());
            }
            let next_e = e_idx.checked_add(cnt).ok_or_else(corrupt)?;
            if next_e > ports.len() {
                return Err(corrupt());
            }
            let Some(mut state) = init_arc(y_pos) else {
                if has_wide {
                    wide_cur += count_wide_ports(&ports[e_idx..next_e]) * 4;
                }
                for &code in &ports[e_idx..next_e] {
                    if (code & PORT_MULTI_BIT) != 0 {
                        let ns = read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?;
                        seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                    } else {
                        seg_cur = seg_cur.checked_add(1).ok_or_else(corrupt)?;
                    }
                }
                e_idx = next_e;
                continue;
            };
            for &code in &ports[e_idx..next_e] {
                let (a, b, is_multi) = decode_one_port_v3(code, wide_ports, &mut wide_cur).ok_or_else(corrupt)?;
                let ns = if is_multi {
                    read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?
                } else {
                    1
                };
                let seg_start = seg_cur;
                seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                if seg_cur > segs.len() {
                    return Err(corrupt());
                }
                let a_u = usize::from(a);
                let b_u = usize::from(b);
                if CHECK_MASK && mode == EvalMode::General && ns > 1 {
                    let sp = if UP { a_u } else { b_u };
                    if sp < 64 && (active_mask & (1u64 << sp)) == 0 {
                        continue;
                    }
                }
                let (w, best_rel) = eval_entry_mode(&segs[seg_start..seg_cur], d, mode);
                if !is_nonneg_finite(w) {
                    return Err(corrupt());
                }
                on_entry(&mut state, a_u, b_u, w, best_rel, seg_start + best_rel)?;
            }
            e_idx = next_e;
        }
        Ok(())
    }

    #[inline(always)]
    fn resolve_dir_seg_lens_and_wide<const UP: bool>(&self, need_wide: bool) -> Option<(&'a [u8], bool, &'a [u8])> {
        let rest = self.raw.get(self.after_ports_off..)?;
        if UP {
            let (up_sl, up_no_esc) = seg_lens_slice_for(self.up_ports, self.tot_up_entries, self.tot_up_segs, rest)?;
            if !need_wide {
                return Some((up_sl, up_no_esc, &[]));
            }
            let after_up = rest.get(up_sl.len()..)?;
            let (dn_sl, _) = seg_lens_slice_for(self.down_ports, self.tot_dn_entries, self.tot_dn_segs, after_up)?;
            let wide_start = up_sl.len() + dn_sl.len();
            let n_wide = count_wide_ports(self.up_ports) + count_wide_ports(self.down_ports);
            let wide_ports = rest.get(wide_start..wide_start.checked_add(n_wide.checked_mul(4)?)?)?;
            Some((up_sl, up_no_esc, wide_ports))
        } else {
            let (up_sl, _) = seg_lens_slice_for(self.up_ports, self.tot_up_entries, self.tot_up_segs, rest)?;
            let after_up = rest.get(up_sl.len()..)?;
            let (dn_sl, dn_no_esc) = seg_lens_slice_for(self.down_ports, self.tot_dn_entries, self.tot_dn_segs, after_up)?;
            if !need_wide {
                return Some((dn_sl, dn_no_esc, &[]));
            }
            let wide_start = up_sl.len() + dn_sl.len();
            let n_wide = count_wide_ports(self.up_ports) + count_wide_ports(self.down_ports);
            let wide_ports = rest.get(wide_start..wide_start.checked_add(n_wide.checked_mul(4)?)?)?;
            Some((dn_sl, dn_no_esc, wide_ports))
        }
    }
}

/// Reusable scratch buffer for decoding `SWTTCH03` Cold Record climb payloads with zero
/// per-node allocations and zero witness varint decoding.
#[derive(Default)]
pub struct ColdClimbBufV3 {
    up_head_pos: Vec<u32>,
    arc_lens_ext: Vec<(usize, usize)>,
    loops: Vec<V3LoopSpan>,
    loop_segs: Vec<SegF32>,
}

impl ColdClimbBufV3 {
    pub fn bytes(&self) -> usize {
        self.up_head_pos.capacity() * 4
            + self.arc_lens_ext.capacity() * std::mem::size_of::<(usize, usize)>()
            + self.loops.capacity() * std::mem::size_of::<V3LoopSpan>()
            + self.loop_segs.capacity() * std::mem::size_of::<SegF32>()
    }
}

/// Borrowed climb-only view over a decoded `SWTTCH03` **Cold Record** (`pos >= hot_count`).
pub struct ColdClimbViewV3<'a> {
    pub node_id: u32,
    pub flags_deg: u8,
    pub deg: usize,
    pub parent_pos: u32,
    pub tot_up_entries: usize,
    pub tot_dn_entries: usize,
    pub tot_up_segs: usize,
    pub tot_dn_segs: usize,
    pub up_head_pos: &'a [u32],
    arc_lens_raw: &'a [u8],
    arc_lens_ext: &'a [(usize, usize)],
    pub up_ports: &'a [u8],
    pub down_ports: &'a [u8],
    pub up_seg_lens: &'a [u8],
    pub down_seg_lens: &'a [u8],
    wide_ports: &'a [u8],
    up_segs_bytes: &'a [u8],
    down_segs_bytes: &'a [u8],
    pub loops: &'a [V3LoopSpan],
    pub loop_segs: &'a [SegF32],
}

impl<'a> ColdClimbViewV3<'a> {
    #[inline]
    pub(crate) fn parse(x_pos: u32, n: u32, bytes: &'a [u8], buf: &'a mut ColdClimbBufV3) -> Option<Self> {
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
                deg = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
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

        let mut tot_up_entries = 0usize;
        let mut tot_dn_entries = 0usize;
        if !has_long_arc {
            for &b in arc_lens_raw {
                tot_up_entries += usize::from(b & 0x0F);
                tot_dn_entries += usize::from(b >> 4);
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
                tot_up_entries = tot_up_entries.checked_add(uc)?;
                tot_dn_entries = tot_dn_entries.checked_add(dc)?;
                buf.arc_lens_ext.push((uc, dc));
            }
        }

        let up_p_end = cur.checked_add(tot_up_entries)?;
        let up_ports = bytes.get(cur..up_p_end)?;
        cur = up_p_end;

        let dn_p_end = cur.checked_add(tot_dn_entries)?;
        let down_ports = bytes.get(cur..dn_p_end)?;
        cur = dn_p_end;

        let (up_seg_lens, tot_up_segs, _) = seg_lens_slice_and_sum(up_ports, bytes.get(cur..)?)?;
        cur += up_seg_lens.len();

        let (down_seg_lens, tot_dn_segs, _) = seg_lens_slice_and_sum(down_ports, bytes.get(cur..)?)?;
        cur += down_seg_lens.len();

        let wide_start = cur;
        if has_wide_ports {
            let n_wide = count_wide_ports(up_ports) + count_wide_ports(down_ports);
            cur = cur.checked_add(n_wide.checked_mul(4)?)?;
            if cur > bytes.len() {
                return None;
            }
        }
        let wide_ports = &bytes[wide_start..cur];

        let us_end = cur.checked_add(tot_up_segs.checked_mul(8)?)?;
        let up_segs_bytes = bytes.get(cur..us_end)?;
        cur = us_end;

        let ds_end = cur.checked_add(tot_dn_segs.checked_mul(8)?)?;
        let down_segs_bytes = bytes.get(cur..ds_end)?;
        cur = ds_end;

        buf.loops.clear();
        buf.loop_segs.clear();
        if has_loops {
            if n_loops.saturating_mul(2) > bytes.len().saturating_sub(cur) {
                return None;
            }
            buf.loops.reserve(n_loops);
            for _ in 0..n_loops {
                let (p, q) = read_compact_pq_opt(bytes, &mut cur)?;
                if usize::from(p) >= deg || usize::from(q) >= deg {
                    return None;
                }
                let ns = read_loop_seg_len_opt(bytes, &mut cur)?;
                let seg_bytes = bytes.get(cur..cur.checked_add(ns.checked_mul(8)?)?)?;
                cur += ns * 8;
                let s_start = u32::try_from(buf.loop_segs.len()).ok()?;
                for k in 0..ns {
                    let s = read_seg_f32_unaligned(seg_bytes, k);
                    if !s.w0.is_finite() || s.w0 < 0.0 || !s.l.is_finite() || s.l < 0.0 {
                        return None;
                    }
                    buf.loop_segs.push(s);
                }
                buf.loops.push(V3LoopSpan {
                    p,
                    q,
                    seg_start: s_start,
                    seg_len: u16::try_from(ns).ok()?,
                });
            }
        }

        Some(Self {
            node_id,
            flags_deg,
            deg,
            parent_pos,
            tot_up_entries,
            tot_dn_entries,
            tot_up_segs,
            tot_dn_segs,
            up_head_pos: &buf.up_head_pos,
            arc_lens_raw,
            arc_lens_ext: if has_long_arc { &buf.arc_lens_ext } else { &[] },
            up_ports,
            down_ports,
            up_seg_lens,
            down_seg_lens,
            wide_ports,
            up_segs_bytes,
            down_segs_bytes,
            loops: &buf.loops,
            loop_segs: &buf.loop_segs,
        })
    }

    #[inline(always)]
    pub fn has_loops(&self) -> bool {
        !self.loops.is_empty()
    }

    #[inline(always)]
    pub fn is_fast(&self) -> bool {
        (self.flags_deg & (FLAG_LONG_ARC | FLAG_WIDE_PORTS)) == 0
    }

    /// Evaluates the closed turn matrix `T^*_v(d)` starting from `raw_turns`.
    #[inline]
    pub fn eval_loop_matrix_at(&self, raw_turns: &[f32], d: f32, out: &mut Vec<f32>) {
        out.clear();
        out.extend_from_slice(raw_turns);
        if self.loops.is_empty() {
            return;
        }
        let deg = self.deg;
        for l in self.loops {
            let s0 = l.seg_start as usize;
            let s1 = s0 + usize::from(l.seg_len);
            let (w, _) = eval_entry_at(&self.loop_segs[s0..s1], d);
            let idx = usize::from(l.p) * deg + usize::from(l.q);
            if w < out[idx] {
                out[idx] = w;
            }
        }
    }

    /// Like [`Self::eval_loop_matrix_at`], also populating `used_loop[p * deg + q]`.
    #[inline]
    pub fn eval_loop_matrix_with_flags_at(&self, raw_turns: &[f32], d: f32, out: &mut Vec<f32>, used_loop: &mut Vec<bool>) {
        out.clear();
        out.extend_from_slice(raw_turns);
        used_loop.clear();
        used_loop.resize(raw_turns.len(), false);
        if self.loops.is_empty() {
            return;
        }
        let deg = self.deg;
        for l in self.loops {
            let s0 = l.seg_start as usize;
            let s1 = s0 + usize::from(l.seg_len);
            let (w, _) = eval_entry_at(&self.loop_segs[s0..s1], d);
            let idx = usize::from(l.p) * deg + usize::from(l.q);
            if w < out[idx] {
                out[idx] = w;
                used_loop[idx] = true;
            }
        }
    }

    /// Collects a `u16` bitmask of active `a` ports (`UP == true`) or `b` ports (`UP == false`).
    #[inline(always)]
    pub fn collect_port_mask<const UP: bool>(&self, full_mask: u16) -> u16 {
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
                let Some((a, b, _)) = decode_one_port_v3(code, self.wide_ports, &mut wide_cur) else {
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

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs evaluating each entry at `d`,
    /// calling `on_entry(&mut state, a, b, best_w_f32, best_seg_in_entry, best_seg_flat_idx)`.
    #[inline(always)]
    pub fn scan_arcs_at<const UP: bool, S, E>(
        &self,
        d: f32,
        init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, f32, usize, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        match self.scan_arcs_filtered::<UP, false, S, Option<E>>(
            d,
            EvalMode::General,
            u64::MAX,
            || None,
            init_arc,
            |state, a, b, w, rel, flat| on_entry(state, a, b, w, rel, flat).map_err(Some),
        ) {
            Ok(()) | Err(None) => Ok(()),
            Err(Some(e)) => Err(e),
        }
    }

    /// Scans upward (`UP == true`) or downward (`UP == false`) arcs with endpoint fast-paths,
    /// branchless multi-segment decoding, pure-FP finiteness checks, and optional `active_mask`
    /// port filtering before reading multi-segment envelopes (single hot `on_entry` callsite so
    /// closures inline cleanly).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn scan_arcs_filtered<const UP: bool, const CHECK_MASK: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        active_mask: u64,
        corrupt: impl Fn() -> E,
        mut init_arc: impl FnMut(u32) -> Option<S>,
        mut on_entry: impl FnMut(&mut S, usize, usize, f32, usize, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        static ONE_SEG_SENTINEL: [u8; 1] = [1];
        let (ports, seg_lens, seg_bytes, tot_segs) = if UP {
            (self.up_ports, self.up_seg_lens, self.up_segs_bytes, self.tot_up_segs)
        } else {
            (self.down_ports, self.down_seg_lens, self.down_segs_bytes, self.tot_dn_segs)
        };

        if self.is_fast() && (seg_lens.is_empty() || all_simple_seg_lens(seg_lens)) {
            let sl_len = seg_lens.len();
            let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
            let sl_last = sl_slice.len() - 1;
            let mut sl_cur = 0usize;
            let mut seg_cur = 0usize;
            let mut e_idx = 0usize;
            let mut skip_start = 0usize;
            let mut skip_cnt = 0usize;
            for (&y_pos, &b_len) in self.up_head_pos.iter().zip(self.arc_lens_raw) {
                let cnt = usize::from(if UP { b_len & 0x0F } else { b_len >> 4 });
                if cnt == 0 {
                    continue;
                }
                let next_e = e_idx + cnt;
                if next_e > ports.len() {
                    return Err(corrupt());
                }
                let Some(mut state) = init_arc(y_pos) else {
                    if sl_len == 0 {
                        seg_cur += cnt;
                    } else {
                        if skip_cnt == 0 {
                            skip_start = e_idx;
                        }
                        skip_cnt += cnt;
                    }
                    e_idx = next_e;
                    continue;
                };
                if skip_cnt > 0 {
                    if !skip_ports_from_rest(&ports[skip_start..skip_start + skip_cnt], seg_lens, &mut sl_cur, &mut seg_cur) {
                        return Err(corrupt());
                    }
                    skip_cnt = 0;
                }
                for &code in &ports[e_idx..next_e] {
                    let multi = usize::from(code >> 7);
                    let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
                    let ns = if multi != 0 { sl_byte } else { 1 };
                    sl_cur += multi;
                    let seg_start = seg_cur;
                    seg_cur += ns;
                    if seg_cur > tot_segs {
                        return Err(corrupt());
                    }
                    let val = code & PORT_VALUE_MASK;
                    if val >= 0x40 {
                        return Err(corrupt());
                    }
                    let a = usize::from(val >> 3);
                    let b = usize::from(val & 0x07);
                    let (w, best_rel) = if mode == EvalMode::DMin {
                        (read_seg_f32_unaligned(seg_bytes, seg_start).eval_f32(d), 0)
                    } else if mode == EvalMode::DMax {
                        let rel = ns - 1;
                        (read_seg_f32_unaligned(seg_bytes, seg_start + rel).eval_f32(d), rel)
                    } else if ns == 1 {
                        (read_seg_f32_unaligned(seg_bytes, seg_start).eval_f32(d), 0)
                    } else {
                        if CHECK_MASK {
                            let sp = if UP { a } else { b };
                            if (active_mask & (1u64 << sp)) == 0 {
                                continue;
                            }
                        }
                        eval_unaligned_segs_multi_outline(seg_bytes, seg_start, ns, d)
                    };
                    if !is_nonneg_finite(w) {
                        return Err(corrupt());
                    }
                    on_entry(&mut state, a, b, w, best_rel, seg_start + best_rel)?;
                }
                if sl_cur > sl_len {
                    return Err(corrupt());
                }
                e_idx = next_e;
            }
            return Ok(());
        }

        self.scan_arcs_slow::<UP, CHECK_MASK, S, E>(d, mode, active_mask, &corrupt, &mut init_arc, &mut on_entry)
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn scan_arcs_slow<const UP: bool, const CHECK_MASK: bool, S, E>(
        &self,
        d: f32,
        mode: EvalMode,
        active_mask: u64,
        corrupt: &dyn Fn() -> E,
        init_arc: &mut dyn FnMut(u32) -> Option<S>,
        on_entry: DynArcEntryCb<'_, S, E>,
    ) -> Result<(), E> {
        let (ports, seg_lens, seg_bytes, tot_segs) = if UP {
            (self.up_ports, self.up_seg_lens, self.up_segs_bytes, self.tot_up_segs)
        } else {
            (self.down_ports, self.down_seg_lens, self.down_segs_bytes, self.tot_dn_segs)
        };
        let has_long = (self.flags_deg & FLAG_LONG_ARC) != 0;
        let has_wide = (self.flags_deg & FLAG_WIDE_PORTS) != 0;
        let mut wide_cur = if has_wide && !UP { count_wide_ports(self.up_ports) * 4 } else { 0 };
        let mut sl_cur = 0usize;
        let mut seg_cur = 0usize;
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
            let next_e = e_idx.checked_add(cnt).ok_or_else(corrupt)?;
            if next_e > ports.len() {
                return Err(corrupt());
            }
            let Some(mut state) = init_arc(y_pos) else {
                if has_wide {
                    wide_cur += count_wide_ports(&ports[e_idx..next_e]) * 4;
                }
                for &code in &ports[e_idx..next_e] {
                    if (code & PORT_MULTI_BIT) != 0 {
                        let ns = read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?;
                        seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                    } else {
                        seg_cur = seg_cur.checked_add(1).ok_or_else(corrupt)?;
                    }
                }
                e_idx = next_e;
                continue;
            };
            for &code in &ports[e_idx..next_e] {
                let (a, b, is_multi) = decode_one_port_v3(code, self.wide_ports, &mut wide_cur).ok_or_else(corrupt)?;
                let ns = if is_multi {
                    read_seg_len_multi_opt(seg_lens, &mut sl_cur).ok_or_else(corrupt)?
                } else {
                    1
                };
                let seg_start = seg_cur;
                seg_cur = seg_cur.checked_add(ns).ok_or_else(corrupt)?;
                if seg_cur > tot_segs {
                    return Err(corrupt());
                }
                let a_u = usize::from(a);
                let b_u = usize::from(b);
                if CHECK_MASK && mode == EvalMode::General && ns > 1 {
                    let sp = if UP { a_u } else { b_u };
                    if sp < 64 && (active_mask & (1u64 << sp)) == 0 {
                        continue;
                    }
                }
                let (w, best_rel) = match mode {
                    EvalMode::DMin => (read_seg_f32_unaligned(seg_bytes, seg_start).eval_f32(d), 0),
                    EvalMode::DMax => {
                        let rel = ns - 1;
                        (read_seg_f32_unaligned(seg_bytes, seg_start + rel).eval_f32(d), rel)
                    }
                    EvalMode::General => eval_unaligned_segs_at(seg_bytes, seg_start, ns, d),
                };
                if !is_nonneg_finite(w) {
                    return Err(corrupt());
                }
                on_entry(&mut state, a_u, b_u, w, best_rel, seg_start + best_rel)?;
            }
            e_idx = next_e;
        }
        Ok(())
    }

    /// Reads the `seg_idx`-th unaligned segment (`UP == true` for `up_segs`, `false` for `down_segs`).
    #[inline(always)]
    pub fn seg_at<const UP: bool>(&self, seg_idx: usize) -> Option<SegF32> {
        let (bytes, max_s) = if UP {
            (self.up_segs_bytes, self.tot_up_segs)
        } else {
            (self.down_segs_bytes, self.tot_dn_segs)
        };
        (seg_idx < max_s).then(|| read_seg_f32_unaligned(bytes, seg_idx))
    }
}

/// Zero-allocation witness lookup directly on raw `SWTTCH03` cold record bytes.
fn lookup_cold_witness_v3(x_pos: u32, bytes: &[u8], head_pos: u32, upward: bool, a: u16, b: u16, seg_idx: usize) -> Option<(SegF32, u32)> {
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

    let mut y_cur = x_pos;
    let mut found_arc = None;
    for k in 0..live_up {
        let gap = decode_uleb128(bytes, &mut cur)?;
        if gap == 0 || gap > y_cur {
            return None;
        }
        y_cur -= gap;
        if y_cur == head_pos {
            found_arc = Some(k);
        }
    }
    let target_arc = found_arc?;

    let arc_lens_raw = bytes.get(cur..cur.checked_add(live_up)?)?;
    cur += live_up;
    let mut tot_up_e = 0usize;
    let mut tot_dn_e = 0usize;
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
            target_off = if upward { tot_up_e } else { tot_dn_e };
            target_cnt = if upward { uc } else { dc };
        }
        tot_up_e = tot_up_e.checked_add(uc)?;
        tot_dn_e = tot_dn_e.checked_add(dc)?;
    }

    let up_ports = bytes.get(cur..cur.checked_add(tot_up_e)?)?;
    cur += tot_up_e;
    let dn_ports = bytes.get(cur..cur.checked_add(tot_dn_e)?)?;
    cur += tot_dn_e;

    let usl_start = cur;
    let mut tot_up_s = 0usize;
    for &c in up_ports {
        tot_up_s = tot_up_s.checked_add(if (c & PORT_MULTI_BIT) != 0 {
            read_seg_len_multi_opt(bytes, &mut cur)?
        } else {
            1
        })?;
    }
    let up_seg_lens = &bytes[usl_start..cur];

    let dsl_start = cur;
    let mut tot_dn_s = 0usize;
    for &c in dn_ports {
        tot_dn_s = tot_dn_s.checked_add(if (c & PORT_MULTI_BIT) != 0 {
            read_seg_len_multi_opt(bytes, &mut cur)?
        } else {
            1
        })?;
    }
    let dn_seg_lens = &bytes[dsl_start..cur];

    let wide_start = cur;
    if has_wide_ports {
        let n_wide = count_wide_ports(up_ports) + count_wide_ports(dn_ports);
        cur = cur.checked_add(n_wide.checked_mul(4)?)?;
        if cur > bytes.len() {
            return None;
        }
    }
    let wide_ports = &bytes[wide_start..cur];

    let us_start = cur;
    cur = cur.checked_add(tot_up_s.checked_mul(8)?)?;
    let ds_start = cur;
    cur = cur.checked_add(tot_dn_s.checked_mul(8)?)?;
    if cur > bytes.len() {
        return None;
    }
    let up_segs_bytes = &bytes[us_start..ds_start];
    let dn_segs_bytes = &bytes[ds_start..cur];

    // Locate `(a, b)` in target arc and determine its flat segment index.
    let (ports, seg_lens, segs_bytes) = if upward {
        (up_ports, up_seg_lens, up_segs_bytes)
    } else {
        (dn_ports, dn_seg_lens, dn_segs_bytes)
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
    let (mut sl_cur, mut seg_cur) = advance_seg_cursor(&ports[..target_off], seg_lens)?;
    let mut match_flat = None;
    for i in 0..target_cnt {
        let (ea, eb, is_multi) = decode_one_port_v3(ports[target_off + i], wide_ports, &mut wide_cur)?;
        let ns = if is_multi { read_seg_len_multi_opt(seg_lens, &mut sl_cur)? } else { 1 };
        if ea == a && eb == b {
            if seg_idx >= ns {
                return None;
            }
            match_flat = Some(seg_cur + seg_idx);
            break;
        }
        seg_cur = seg_cur.checked_add(ns)?;
    }
    let flat_in_dir = match_flat?;
    let seg = read_seg_f32_unaligned(segs_bytes, flat_in_dir);

    // Skip compact cold loops to reach `sc_bits`.
    if has_loops {
        for _ in 0..n_loops {
            let _ = read_compact_pq_opt(bytes, &mut cur)?;
            let ns = read_loop_seg_len_opt(bytes, &mut cur)?;
            cur = cur.checked_add(ns.checked_mul(8)?)?;
            if cur > bytes.len() {
                return None;
            }
        }
    }

    let tot_segs = tot_up_s.checked_add(tot_dn_s)?;
    let sc_byte_len = tot_segs.div_ceil(8);
    let sc_bits = bytes.get(cur..cur.checked_add(sc_byte_len)?)?;
    cur += sc_byte_len;

    let bit_idx = if upward { flat_in_dir } else { tot_up_s + flat_in_dir };
    if (sc_bits[bit_idx >> 3] & (1u8 << (bit_idx & 7))) == 0 {
        return Some((seg, NONE));
    }
    let skip_wits = count_bits_before(sc_bits, bit_idx);
    for _ in 0..skip_wits {
        decode_uleb128(bytes, &mut cur)?;
    }
    let delta = decode_uleb128(bytes, &mut cur)?;
    if delta == 0 {
        return None;
    }
    Some((seg, x_pos.checked_add(delta)?))
}

/// Zero-allocation loop segment + loop_wits lookup directly on raw `SWTTCH03` cold record bytes.
fn lookup_cold_loop_witness_v3(x_pos: u32, bytes: &[u8], target_p: u16, target_q: u16, seg_idx: usize, wits_out: &mut Vec<u32>) -> Option<SegF32> {
    if bytes.len() < 6 {
        return None;
    }
    let flags_deg = bytes[4];
    if (flags_deg & FLAG_HAS_LOOPS) == 0 {
        return None;
    }
    let live_up_u8 = bytes[5];
    let parent_inline = (flags_deg & FLAG_PARENT_INLINE) != 0;
    let has_long_arc = (flags_deg & FLAG_LONG_ARC) != 0;
    let has_wide_ports = (flags_deg & FLAG_WIDE_PORTS) != 0;
    let large_counts = (flags_deg & FLAG_LARGE_COUNTS) != 0;

    let mut cur = 6usize;
    if parent_inline {
        cur += 4;
    }
    let mut n_loops = usize::from(*bytes.get(cur)?);
    let mut n_loop_wits = usize::from(*bytes.get(cur + 1)?);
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
        if n_loop_wits == 255 {
            n_loop_wits = usize::from(u16::from_le_bytes(bytes.get(cur..cur + 2)?.try_into().unwrap()));
            cur += 2;
        }
    }

    for _ in 0..live_up {
        decode_uleb128(bytes, &mut cur)?;
    }
    let arc_lens_raw = bytes.get(cur..cur.checked_add(live_up)?)?;
    cur += live_up;
    let mut tot_up_e = 0usize;
    let mut tot_dn_e = 0usize;
    for &bl in arc_lens_raw {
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
        tot_up_e = tot_up_e.checked_add(uc)?;
        tot_dn_e = tot_dn_e.checked_add(dc)?;
    }
    let up_ports = bytes.get(cur..cur.checked_add(tot_up_e)?)?;
    cur += tot_up_e;
    let dn_ports = bytes.get(cur..cur.checked_add(tot_dn_e)?)?;
    cur += tot_dn_e;

    let mut tot_segs = 0usize;
    for &c in up_ports {
        tot_segs = tot_segs.checked_add(if (c & PORT_MULTI_BIT) != 0 {
            read_seg_len_multi_opt(bytes, &mut cur)?
        } else {
            1
        })?;
    }
    for &c in dn_ports {
        tot_segs = tot_segs.checked_add(if (c & PORT_MULTI_BIT) != 0 {
            read_seg_len_multi_opt(bytes, &mut cur)?
        } else {
            1
        })?;
    }
    if has_wide_ports {
        let n_wide = count_wide_ports(up_ports) + count_wide_ports(dn_ports);
        cur = cur.checked_add(n_wide.checked_mul(4)?)?;
    }
    cur = cur.checked_add(tot_segs.checked_mul(8)?)?;
    if cur > bytes.len() {
        return None;
    }

    let target = (target_p, target_q);
    let mut found_seg: Option<SegF32> = None;
    for _ in 0..n_loops {
        let (p, q) = read_compact_pq_opt(bytes, &mut cur)?;
        let ns = read_loop_seg_len_opt(bytes, &mut cur)?;
        let seg_bytes = bytes.get(cur..cur.checked_add(ns.checked_mul(8)?)?)?;
        cur += ns * 8;
        if (p, q) == target {
            if seg_idx >= ns {
                return None;
            }
            found_seg = Some(read_seg_f32_unaligned(seg_bytes, seg_idx));
        }
    }
    let seg = found_seg?;

    // Skip `sc_bits` and all `mids_delta` to reach `loop_wits_delta`.
    let sc_byte_len = tot_segs.div_ceil(8);
    let sc_bits = bytes.get(cur..cur.checked_add(sc_byte_len)?)?;
    cur += sc_byte_len;
    let n_sc: usize = sc_bits.iter().map(|b| b.count_ones() as usize).sum();
    for _ in 0..n_sc {
        decode_uleb128(bytes, &mut cur)?;
    }

    wits_out.reserve(n_loop_wits);
    for _ in 0..n_loop_wits {
        let delta = decode_uleb128(bytes, &mut cur)?;
        if delta == 0 {
            return None;
        }
        wits_out.push(x_pos.checked_add(delta)?);
    }
    Some(seg)
}

// ============================================================================
// Strict Full O(N) Verification (`validate_v3_deep`)
// ============================================================================

/// Full `O(N)` validation of a mapped `SWTTCH03` table against `g` and `topology`.
///
/// Validates every index table, offset, alignment, record boundary, `node_id`
/// bijection, `parent_pos`, `t_raw`, ports, segment counts, finite non-negative
/// `(w0, l)` with strictly decreasing slopes `l[0] > l[1] > ... >= 0`, shortcut
/// witnesses, parametric loops, and loop witnesses.
pub(crate) fn validate_v3_deep(v3: &V3Data, g: &Graph, h: &Hierarchy, path: &Path) -> Result<()> {
    v3.spec.validate().with_context(|| format!("{}: invalid parametric spec", path.display()))?;
    let n = v3.n;
    let hot_count = v3.hot_count;

    // 1. Validate `hot_ranks` (strictly ascending, `< n`) and `hot_rank_pos` (permutation of `0..hot_count`).
    let mut prev_rank: Option<u32> = None;
    let mut seen_hot_pos = vec![false; hot_count];
    for i in 0..hot_count {
        let r = v3.hot_ranks[i];
        ensure!((r as usize) < n, "{}: hot_ranks[{i}] = {r} out of range (n={n})", path.display());
        if let Some(pr) = prev_rank {
            ensure!(pr < r, "{}: hot_ranks is not strictly ascending at index {i}", path.display());
        }
        prev_rank = Some(r);

        let p = v3.hot_rank_pos[i] as usize;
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
    let rec_total = v3.records.len() as u64;
    for b in 0..n_blocks {
        let b_start = v3.block_off[b];
        let b_end = v3.block_off[b + 1];
        ensure!(
            b_start <= b_end && b_end <= rec_total,
            "{}: invalid block_off[{b}]..[{next}] ({b_start}..{b_end}, total {rec_total})",
            path.display(),
            next = b + 1
        );
        let p_lo = b * V2_BLOCK_SIZE;
        let p_hi = (p_lo + V2_BLOCK_SIZE).min(n);
        ensure!(v3.rec_rel[p_lo] == 0, "{}: rec_rel[{p_lo}] != 0 at block start", path.display());
        let span = b_end - b_start;
        for p in p_lo..p_hi {
            let rel = u64::from(v3.rec_rel[p]);
            ensure!(rel < span, "{}: rec_rel[{p}] = {rel} >= block span {span}", path.display());
            if p + 1 < p_hi {
                let next_rel = u64::from(v3.rec_rel[p + 1]);
                ensure!(
                    rel < next_rel,
                    "{}: rec_rel not strictly increasing at pos {p} ({rel} >= {next_rel})",
                    path.display()
                );
            }
        }
    }

    // 3. Validate every record `pos in 0..n` in ascending `pos` order.
    let mut degs = vec![0u16; n];
    let mut hot_arc_lens = Vec::new();
    let mut hot_up_entries = Vec::new();
    let mut hot_dn_entries = Vec::new();
    let mut hot_loops = Vec::new();
    let mut cold = ColdRecordDecodedV3::default();

    for pos in 0..n {
        let pos_u32 = pos as u32;
        let (start, end) = v3.record_range(pos_u32);
        ensure!(
            start < end && end <= v3.records.len(),
            "{}: invalid record range [{start}..{end}) at pos {pos}",
            path.display()
        );
        let slice = &v3.records[start..end];

        if pos < hot_count {
            ensure!((start & 3) == 0, "{}: hot record pos {pos} offset {start} not 4-byte aligned", path.display());
            ensure!(
                end <= v3.hot_bytes,
                "{}: hot record pos {pos} end {end} > hot_bytes {}",
                path.display(),
                v3.hot_bytes
            );
            let rec = HotRecordV3::parse(slice).with_context(|| format!("{}: hot record pos {pos}", path.display()))?;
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
                    start + rec.consumed == v3.hot_raw_bytes && end == v3.hot_bytes,
                    "{}: final hot record pos {pos} end mismatch (consumed_end={}, hot_raw_bytes={}, end={}, hot_bytes={})",
                    path.display(),
                    start + rec.consumed,
                    v3.hot_raw_bytes,
                    end,
                    v3.hot_bytes
                );
                ensure!(
                    v3.records[v3.hot_raw_bytes..v3.hot_bytes].iter().all(|&b| b == 0),
                    "{}: non-zero padding between hot_raw_bytes and hot_bytes",
                    path.display()
                );
            }

            let deg_x = validate_common_node_v3(v3, g, h, pos_u32, rec.node_id, rec.deg, rec.parent_pos, path)?;
            degs[pos] = u16::try_from(deg_x).context("graph junction degree exceeds u16::MAX")?;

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

            for (ti, &t) in rec.t_raw.iter().enumerate() {
                ensure!(
                    !t.is_nan() && (t == f32::INFINITY || (t.is_finite() && t >= 0.0)),
                    "{}: invalid hot t_raw[{ti}] = {t} at pos {pos}",
                    path.display()
                );
            }

            rec.decode_arc_lens(&mut hot_arc_lens)
                .with_context(|| format!("{}: hot arc_lens at pos {pos}", path.display()))?;
            rec.decode_entries(&mut hot_up_entries, &mut hot_dn_entries)
                .with_context(|| format!("{}: hot entries at pos {pos}", path.display()))?;
            rec.decode_loops(&mut hot_loops)
                .with_context(|| format!("{}: hot loops at pos {pos}", path.display()))?;

            validate_entries_v3(
                pos_u32,
                n,
                deg_x,
                &degs,
                rec.up_head_pos,
                &hot_arc_lens,
                &hot_up_entries,
                &hot_dn_entries,
                rec.up_segs,
                rec.down_segs,
                rec.up_mids,
                rec.down_mids,
                path,
            )?;
            validate_loops_and_wits_v3(pos_u32, n, deg_x, &hot_loops, rec.loop_segs, rec.loop_wits, path)?;
        } else {
            ensure!(
                start >= v3.hot_bytes,
                "{}: cold record pos {pos} start {start} < hot_bytes {}",
                path.display(),
                v3.hot_bytes
            );
            let consumed = decode_cold_record_v3(pos_u32, slice, &mut cold).with_context(|| format!("{}: cold record pos {pos}", path.display()))?;
            ensure!(
                consumed == slice.len(),
                "{}: cold record pos {pos} consumed {consumed} != slice len {}",
                path.display(),
                slice.len()
            );

            let deg_x = validate_common_node_v3(v3, g, h, pos_u32, cold.node_id, cold.deg, cold.parent_pos, path)?;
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

            validate_entries_v3(
                pos_u32,
                n,
                deg_x,
                &degs,
                &cold.up_head_pos,
                &cold.arc_lens,
                &cold.up_entries,
                &cold.dn_entries,
                &cold.up_segs,
                &cold.dn_segs,
                &cold.up_mids,
                &cold.dn_mids,
                path,
            )?;
            validate_loops_and_wits_v3(pos_u32, n, deg_x, &cold.loops, &cold.loop_segs, &cold.loop_wits, path)?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_common_node_v3(v3: &V3Data, g: &Graph, h: &Hierarchy, pos: u32, node_id: u32, rec_deg: usize, rec_parent_pos: u32, path: &Path) -> Result<usize> {
    let n = v3.n;
    ensure!(
        (node_id as usize) < g.n_nodes(),
        "{}: node_id {node_id} out of range at pos {pos}",
        path.display()
    );
    let r = h.rank[node_id as usize];
    ensure!((r as usize) < n, "{}: topology rank {r} out of range for node {node_id}", path.display());
    let expected_pos = v3
        .rank_to_pos_checked(r)
        .with_context(|| format!("{}: corrupt hot_rank_pos mapping for rank {r} at pos {pos}", path.display()))?;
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
        v3.rank_to_pos_checked(par_r)
            .with_context(|| format!("{}: corrupt hot_rank_pos mapping for parent rank {par_r} at pos {pos}", path.display()))?
    };
    ensure!(
        rec_parent_pos == expected_par_pos,
        "{}: parent_pos mismatch at pos {pos} (record {rec_parent_pos} != expected {expected_par_pos})",
        path.display()
    );
    Ok(deg_x)
}

fn validate_seg_slice(segs: &[SegF32], label: &str, pos: u32, path: &Path) -> Result<()> {
    ensure!(!segs.is_empty(), "{}: empty {label} segment slice at pos {pos}", path.display());
    for (i, s) in segs.iter().enumerate() {
        ensure!(
            s.w0.is_finite() && s.w0 >= 0.0 && s.l.is_finite() && s.l >= 0.0,
            "{}: invalid {label} segment ({}, {}) at pos {pos}",
            path.display(),
            s.w0,
            s.l
        );
        if i > 0 {
            ensure!(
                segs[i - 1].l > s.l,
                "{}: {label} slopes not strictly decreasing at pos {pos} ({} <= {})",
                path.display(),
                segs[i - 1].l,
                s.l
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_entries_v3(
    pos: u32,
    n: usize,
    deg_x: usize,
    degs: &[u16],
    up_head_pos: &[u32],
    arc_lens: &[(usize, usize)],
    up_entries: &[V3DecodedEntry],
    dn_entries: &[V3DecodedEntry],
    up_segs: &[SegF32],
    dn_segs: &[SegF32],
    up_mids: &[u32],
    dn_mids: &[u32],
    path: &Path,
) -> Result<()> {
    let mut u_off = 0usize;
    let mut d_off = 0usize;
    for (&y_pos, &(uc, dc)) in up_head_pos.iter().zip(arc_lens) {
        ensure!(uc + dc > 0, "{}: empty arc at pos {pos} -> {y_pos}", path.display());
        let deg_y = usize::from(degs[y_pos as usize]);
        for e in &up_entries[u_off..u_off + uc] {
            ensure!(
                usize::from(e.a) < deg_x && usize::from(e.b) < deg_y,
                "{}: up port ({}, {}) out of bounds ({deg_x}, {deg_y}) at pos {pos}",
                path.display(),
                e.a,
                e.b
            );
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            validate_seg_slice(&up_segs[s0..s1], "up", pos, path)?;
            for &mid in &up_mids[s0..s1] {
                if mid != NONE {
                    ensure!(mid > pos && (mid as usize) < n, "{}: up mid {mid} out of range at pos {pos}", path.display());
                }
            }
        }
        u_off += uc;

        for e in &dn_entries[d_off..d_off + dc] {
            ensure!(
                usize::from(e.a) < deg_y && usize::from(e.b) < deg_x,
                "{}: down port ({}, {}) out of bounds ({deg_y}, {deg_x}) at pos {pos}",
                path.display(),
                e.a,
                e.b
            );
            let s0 = e.seg_start as usize;
            let s1 = s0 + usize::from(e.seg_len);
            validate_seg_slice(&dn_segs[s0..s1], "down", pos, path)?;
            for &mid in &dn_mids[s0..s1] {
                if mid != NONE {
                    ensure!(mid > pos && (mid as usize) < n, "{}: down mid {mid} out of range at pos {pos}", path.display());
                }
            }
        }
        d_off += dc;
    }
    ensure!(
        u_off == up_entries.len() && d_off == dn_entries.len(),
        "{}: entry sum mismatch at pos {pos}",
        path.display()
    );
    Ok(())
}

fn validate_loops_and_wits_v3(pos: u32, n: usize, deg_x: usize, loops: &[V3LoopSpan], loop_segs: &[SegF32], loop_wits: &[u32], path: &Path) -> Result<()> {
    let mut prev_pq: Option<(u16, u16)> = None;
    for l in loops {
        ensure!(
            usize::from(l.p) < deg_x && usize::from(l.q) < deg_x,
            "{}: loop entry ports ({}, {}) out of bounds ({deg_x}) at pos {pos}",
            path.display(),
            l.p,
            l.q
        );
        if let Some(prev) = prev_pq {
            ensure!(prev < (l.p, l.q), "{}: loops not strictly ascending at pos {pos}", path.display());
        }
        prev_pq = Some((l.p, l.q));
        let s0 = l.seg_start as usize;
        let s1 = s0 + usize::from(l.seg_len);
        validate_seg_slice(&loop_segs[s0..s1], "loop", pos, path)?;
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

/// Verifies that a parametric `SWTTCH03` table evaluated at `d` matches a scalar
/// `SWTTCH02` table built at `d`:
/// - Every shared entry matches in weight (`< max_rel_err`) and resolves via `lookup_witness_v3`.
/// - Any entry kept by scalar V2 (`PERFECT_EPS_REL = 1e-5`) and pruned by parametric V3
///   (`PHASE2_MATCH_REL = 1e-6`) is mathematically proven dominated via exact V3 bidirectional
///   climb (`C_v3((x, p) -> (y, q)) <= T^*_x[p, a] + w_v2 + T^*_y[b, q]` for every `(p, q)`).
/// - Every hot closed turn matrix `T^*_v(d)` matches scalar V2's `t_star` (`< max_rel_err`).
///
/// Returns `(matched_entries, checked_hot_turns)`.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn assert_v2_v3_weight_parity(
    v2_tt: &super::super::TurnTable,
    v3_tt: &super::super::TurnTable,
    g: &Graph,
    m: &crate::cost::Metric,
    d: f32,
    max_rel_err: f64,
) -> Result<(usize, usize)> {
    use std::collections::{BTreeMap, HashMap};

    let v2 = v2_tt.v2().context("expected SWTTCH02 TurnTable")?;
    let v3 = v3_tt.v3().context("expected SWTTCH03 TurnTable")?;
    ensure!(v2.n == v3.n, "V2/V3 node count mismatch ({} != {})", v2.n, v3.n);
    ensure!(v2.hot_count == v3.hot_count, "V2/V3 hot_count mismatch ({} != {})", v2.hot_count, v3.hot_count);

    type EntryKey = (u32, u32, bool, u16, u16);
    let mut w_v2: BTreeMap<EntryKey, f32> = BTreeMap::new();
    let mut cbuf2 = super::super::v2::ColdClimbBuf::default();
    for pos in 0..v2.n as u32 {
        if v2.is_hot(pos) {
            let hv = v2.hot_climb(pos).context("hot V2 climb decode failed")?;
            let _ = hv.scan_arcs::<true, u32, ()>(Some, |y, _, a, b, w| {
                w_v2.insert((pos, *y, true, a as u16, b as u16), w);
                Ok(())
            });
            let _ = hv.scan_arcs::<false, u32, ()>(Some, |y, _, a, b, w| {
                w_v2.insert((pos, *y, false, a as u16, b as u16), w);
                Ok(())
            });
        } else {
            let cv = v2.cold_climb(pos, &mut cbuf2).context("cold V2 climb decode failed")?;
            let _ = cv.scan_arcs::<true, u32, ()>(Some, |y, _, a, b, w| {
                w_v2.insert((pos, *y, true, a as u16, b as u16), w);
                Ok(())
            });
            let _ = cv.scan_arcs::<false, u32, ()>(Some, |y, _, a, b, w| {
                w_v2.insert((pos, *y, false, a as u16, b as u16), w);
                Ok(())
            });
        }
    }

    let mut w_v3: BTreeMap<EntryKey, (f32, usize)> = BTreeMap::new();
    let mut cbuf3 = ColdClimbBufV3::default();
    for pos in 0..v3.n as u32 {
        if v3.is_hot(pos) {
            let hv = v3.hot_climb(pos).context("hot V3 climb decode failed")?;
            let _ = hv.scan_arcs_at::<true, u32, ()>(d, Some, |y, a, b, w, rel, _| {
                w_v3.insert((pos, *y, true, a as u16, b as u16), (w, rel));
                Ok(())
            });
            let _ = hv.scan_arcs_at::<false, u32, ()>(d, Some, |y, a, b, w, rel, _| {
                w_v3.insert((pos, *y, false, a as u16, b as u16), (w, rel));
                Ok(())
            });
        } else {
            let cv = v3.cold_climb(pos, &mut cbuf3).context("cold V3 climb decode failed")?;
            let _ = cv.scan_arcs_at::<true, u32, ()>(d, Some, |y, a, b, w, rel, _| {
                w_v3.insert((pos, *y, true, a as u16, b as u16), (w, rel));
                Ok(())
            });
            let _ = cv.scan_arcs_at::<false, u32, ()>(d, Some, |y, a, b, w, rel, _| {
                w_v3.insert((pos, *y, false, a as u16, b as u16), (w, rel));
                Ok(())
            });
        }
    }

    // Helper computing closed turn matrix `T^*_v(d)` for any `pos` (hot or cold).
    let mut dir_ok: Option<Vec<bool>> = None;
    let mut raw_turns_for = |pos: u32, out: &mut Vec<f32>| -> Result<usize> {
        let deg = v3.record_deg(pos).context("record_deg failed")?;
        if v3.is_hot(pos) {
            v3.eval_loop_matrix_at(pos, d, None, out).context("hot eval_loop_matrix_at failed")?;
            return Ok(deg);
        }
        let ok = dir_ok.get_or_insert_with(|| {
            (0..g.n_edges() as u32 * 2)
                .map(|de| super::super::public_weight(g, m, de).is_finite())
                .collect()
        });
        let nid = v3.record_node_id(pos).context("record_node_id failed")?;
        let arcs = g.out_arcs(nid);
        let mut raw = vec![f32::INFINITY; deg * deg];
        let mut turns = Vec::new();
        for (p, &arc_p) in arcs.iter().enumerate() {
            let in_de = arc_p ^ 1;
            if !ok[in_de as usize] {
                continue;
            }
            m.turns_from_allowed(in_de, &mut turns, |_, out_de| ok[out_de as usize]);
            for (q, &t) in turns.iter().enumerate() {
                if t.is_finite() {
                    raw[p * deg + q] = if t == 0.0 { 0.0 } else { t };
                }
            }
        }
        v3.eval_loop_matrix_at(pos, d, Some(&raw), out).context("cold eval_loop_matrix_at failed")?;
        Ok(deg)
    };

    type DominatedPair = (usize, Vec<f32>, usize, Vec<f32>, Vec<f64>);
    let mut climb_v3_pair_costs = |src_pos: u32, dst_pos: u32| -> Result<DominatedPair> {
        let mut t_cache: HashMap<u32, (usize, Vec<f32>)> = HashMap::new();
        let mut get_t = |pos: u32| -> Result<(usize, Vec<f32>)> {
            if let Some(entry) = t_cache.get(&pos) {
                return Ok(entry.clone());
            }
            let mut mat = Vec::new();
            let deg = raw_turns_for(pos, &mut mat)?;
            t_cache.insert(pos, (deg, mat.clone()));
            Ok((deg, mat))
        };

        let (d_src, t_src) = get_t(src_pos)?;
        let (d_dst, t_dst) = get_t(dst_pos)?;

        let mut fwd_chain = Vec::new();
        let mut cur = src_pos;
        while cur != NONE {
            fwd_chain.push(cur);
            cur = v3.record_parent_pos(cur).context("record_parent_pos failed")?;
        }
        let mut bwd_chain = Vec::new();
        let mut cur = dst_pos;
        while cur != NONE {
            bwd_chain.push(cur);
            cur = v3.record_parent_pos(cur).context("record_parent_pos failed")?;
        }

        let mut fwd_out: Vec<HashMap<u32, Vec<f64>>> = vec![HashMap::new(); d_src];
        let mut cbuf = ColdClimbBufV3::default();
        for (p, fwd_p) in fwd_out.iter_mut().enumerate() {
            let mut in_map: HashMap<u32, Vec<f64>> = HashMap::new();
            let mut out_map: HashMap<u32, Vec<f64>> = HashMap::new();
            let mut start_out = vec![f64::INFINITY; d_src];
            for c in 0..d_src {
                let tv = t_src[p * d_src + c];
                if tv.is_finite() {
                    start_out[c] = f64::from(tv);
                }
            }
            out_map.insert(src_pos, start_out);

            for &u in &fwd_chain {
                if u != src_pos {
                    let Some(in_u) = in_map.get(&u) else { continue };
                    let (du, tu) = get_t(u)?;
                    let mut out_u = vec![f64::INFINITY; du];
                    for (k, &iv) in in_u.iter().enumerate() {
                        if !iv.is_finite() {
                            continue;
                        }
                        for c in 0..du {
                            let tv = tu[k * du + c];
                            if tv.is_finite() {
                                let cand = iv + f64::from(tv);
                                if cand < out_u[c] {
                                    out_u[c] = cand;
                                }
                            }
                        }
                    }
                    out_map.insert(u, out_u);
                }
                let Some(out_u) = out_map.get(&u) else { continue };
                if v3.is_hot(u) {
                    let hv = v3.hot_climb(u).context("hot climb failed")?;
                    let _ = hv.scan_arcs_at::<true, u32, ()>(d, Some, |w, a, b, wt, _, _| {
                        let base = out_u[a];
                        if base.is_finite() {
                            let dw = v3.record_deg(*w).unwrap_or(0);
                            let entry = in_map.entry(*w).or_insert_with(|| vec![f64::INFINITY; dw]);
                            let cand = base + f64::from(wt);
                            if cand < entry[b] {
                                entry[b] = cand;
                            }
                        }
                        Ok(())
                    });
                } else {
                    let cv = v3.cold_climb(u, &mut cbuf).context("cold climb failed")?;
                    let _ = cv.scan_arcs_at::<true, u32, ()>(d, Some, |w, a, b, wt, _, _| {
                        let base = out_u[a];
                        if base.is_finite() {
                            let dw = v3.record_deg(*w).unwrap_or(0);
                            let entry = in_map.entry(*w).or_insert_with(|| vec![f64::INFINITY; dw]);
                            let cand = base + f64::from(wt);
                            if cand < entry[b] {
                                entry[b] = cand;
                            }
                        }
                        Ok(())
                    });
                }
            }
            *fwd_p = out_map;
        }

        let mut best_pq = vec![f64::INFINITY; d_src * d_dst];
        for q in 0..d_dst {
            let mut bwd_out: HashMap<u32, Vec<f64>> = HashMap::new();
            let mut bwd_in: HashMap<u32, Vec<f64>> = HashMap::new();
            let mut dst_out = vec![f64::INFINITY; d_dst];
            dst_out[q] = 0.0;
            bwd_out.insert(dst_pos, dst_out);
            let mut dst_in = vec![f64::INFINITY; d_dst];
            for (k, slot) in dst_in.iter_mut().enumerate() {
                let tv = t_dst[k * d_dst + q];
                if tv.is_finite() {
                    *slot = f64::from(tv);
                }
            }
            bwd_in.insert(dst_pos, dst_in);

            for &v in &bwd_chain {
                if v != dst_pos {
                    let Some(out_v) = bwd_out.get(&v) else { continue };
                    let (dv, tv) = get_t(v)?;
                    let mut in_v = vec![f64::INFINITY; dv];
                    for (k, slot) in in_v.iter_mut().enumerate() {
                        for (c, &ov) in out_v.iter().enumerate() {
                            let tc = tv[k * dv + c];
                            if ov.is_finite() && tc.is_finite() {
                                let cand = f64::from(tc) + ov;
                                if cand < *slot {
                                    *slot = cand;
                                }
                            }
                        }
                    }
                    bwd_in.insert(v, in_v);
                }
                let Some(in_v) = bwd_in.get(&v) else { continue };
                if v3.is_hot(v) {
                    let hv = v3.hot_climb(v).context("hot climb failed")?;
                    let _ = hv.scan_arcs_at::<false, u32, ()>(d, Some, |w, a, b, wt, _, _| {
                        let base = in_v[b];
                        if base.is_finite() {
                            let dw = v3.record_deg(*w).unwrap_or(0);
                            let entry = bwd_out.entry(*w).or_insert_with(|| vec![f64::INFINITY; dw]);
                            let cand = f64::from(wt) + base;
                            if cand < entry[a] {
                                entry[a] = cand;
                            }
                        }
                        Ok(())
                    });
                } else {
                    let cv = v3.cold_climb(v, &mut cbuf).context("cold climb failed")?;
                    let _ = cv.scan_arcs_at::<false, u32, ()>(d, Some, |w, a, b, wt, _, _| {
                        let base = in_v[b];
                        if base.is_finite() {
                            let dw = v3.record_deg(*w).unwrap_or(0);
                            let entry = bwd_out.entry(*w).or_insert_with(|| vec![f64::INFINITY; dw]);
                            let cand = f64::from(wt) + base;
                            if cand < entry[a] {
                                entry[a] = cand;
                            }
                        }
                        Ok(())
                    });
                }
            }

            for (p, fwd_p) in fwd_out.iter().enumerate() {
                let mut best = f64::INFINITY;
                for (&m_pos, f_vec) in fwd_p {
                    if let Some(b_vec) = bwd_out.get(&m_pos) {
                        for (&fv, &bv) in f_vec.iter().zip(b_vec.iter()) {
                            let cand = fv + bv;
                            if cand < best {
                                best = cand;
                            }
                        }
                    }
                }
                best_pq[p * d_dst + q] = best;
            }
        }
        Ok((d_src, t_src, d_dst, t_dst, best_pq))
    };

    let mut matched_entries = 0usize;
    let mut dominated_cache: HashMap<(u32, u32), DominatedPair> = HashMap::new();
    for (&k, &wv2) in &w_v2 {
        let (pos, head_pos, upward, a, b) = k;
        if let Some(&(wv3, best_rel)) = w_v3.get(&k) {
            let rel = (f64::from(wv3) - f64::from(wv2)).abs() / f64::from(wv2).abs().max(1.0);
            ensure!(rel < max_rel_err, "d={d}: entry {k:?} weight mismatch: v2={wv2}, v3={wv3}, rel={rel:.3e}");
            let (seg, mid_pos) = v3
                .lookup_witness_v3(pos, head_pos, upward, a, b, best_rel)
                .with_context(|| format!("d={d}: lookup_witness_v3 failed for {k:?} seg_idx={best_rel}"))?;
            let eval_seg = seg.eval_f32(d);
            ensure!(
                (eval_seg - wv3).abs() <= 1e-5 * wv3.abs().max(1.0),
                "d={d}: witness seg eval {eval_seg} != {wv3} for {k:?}"
            );
            ensure!(mid_pos == NONE || mid_pos > pos, "d={d}: invalid mid_pos={mid_pos} for pos={pos}");
            matched_entries += 1;
        } else {
            let (src_pos, dst_pos) = if upward { (pos, head_pos) } else { (head_pos, pos) };
            let (d_src, t_src, d_dst, t_dst, best_pq) = match dominated_cache.get(&(src_pos, dst_pos)) {
                Some(v) => v,
                None => {
                    let computed = climb_v3_pair_costs(src_pos, dst_pos)?;
                    dominated_cache.entry((src_pos, dst_pos)).or_insert(computed)
                }
            };
            let a_u = usize::from(a);
            let b_u = usize::from(b);
            for p in 0..*d_src {
                let ts = t_src[p * d_src + a_u];
                if !ts.is_finite() {
                    continue;
                }
                for q in 0..*d_dst {
                    let td = t_dst[b_u * d_dst + q];
                    if !td.is_finite() {
                        continue;
                    }
                    let via_v2 = f64::from(ts) + f64::from(wv2) + f64::from(td);
                    let via_v3 = best_pq[p * d_dst + q];
                    ensure!(
                        via_v3 <= via_v2 + max_rel_err * via_v2.max(1.0),
                        "d={d}: scalar V2 entry {k:?} (w={wv2}) missing from V3 and NOT dominated at (p={p}, q={q}): via_v2={via_v2:.6}, via_v3={via_v3:.6}"
                    );
                }
            }
        }
    }

    let mut t_v3 = Vec::new();
    let mut checked_turns = 0usize;
    for pos in 0..v3.hot_count as u32 {
        let hv2 = v2.hot_climb(pos).context("hot V2 climb decode failed")?;
        v3.eval_loop_matrix_at(pos, d, None, &mut t_v3).context("hot V3 eval_loop_matrix_at failed")?;
        ensure!(t_v3.len() == hv2.t_star.len(), "hot turn matrix length mismatch at pos {pos}");
        for (idx, (&a, &b)) in t_v3.iter().zip(hv2.t_star.iter()).enumerate() {
            if b.is_finite() {
                let rel = (f64::from(a) - f64::from(b)).abs() / f64::from(b).abs().max(1.0);
                ensure!(rel < max_rel_err, "d={d} pos={pos} turn[{idx}]: v2={b}, v3={a}, rel={rel:.3e}");
            } else {
                ensure!(!a.is_finite(), "d={d} pos={pos} turn[{idx}]: v2=INF, v3={a}");
            }
            checked_turns += 1;
        }
    }

    Ok((matched_entries, checked_turns))
}
