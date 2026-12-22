//! Multifrontal dense scalar customization for CCH hierarchies.
//!
//! Replaces per-junction sparse triangle pulling (`partition_point` lookups into
//! `up_head` behind global level barriers) with dense packed upper-triangular
//! frontal matrices over [`SupernodeTree`]:
//! - Bottom-up directed customization (`basic_directed`, `[f64; 2]` per arc)
//! - Bottom-up symmetric customization (`basic_symmetric`, `f64` per arc)
//! - Top-down perfect / pruned customization (`perfect_directed`)
//!
//! All sequential traversals use explicit heap-allocated DFS stacks and parallel
//! dispatchers unroll single-heavy-child spines iteratively with a bounded
//! multi-way fork depth, guaranteeing O(1) / bounded OS stack usage even on
//! pathologically deep elimination trees.
//!
//! Every arc weight is 100% bit-for-bit identical (`f64::to_bits()`) to the
//! level-by-level sparse reference on any number of Rayon threads (with `-0.0`
//! normalized to `+0.0`).

use super::supernode::{SupernodeTree, tri_len, tri_row_start};
use super::{Hierarchy, Junctions};
use crate::graph::NONE;
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Subtree lower-triangle threshold above which independent subtrees are split
/// across Rayon workers. Below this threshold a subtree runs sequentially on a
/// reusable stack workspace with zero per-supernode heap allocations.
const PAR_SUBTREE_TRIS: u64 = 1 << 15;

/// Maximum genuine multi-way parallel fork depth before switching to the
/// iterative sequential evaluator (bounds OS stack usage on pathological graphs
/// even under `par_subtree_tris = 0`).
const MAX_PAR_DEPTH: u32 = 64;

/// Minimum element count per leaf task when splitting a huge frontal matrix's
/// trailing rows across threads via `rayon::join`.
const PAR_FRONT_CHUNK_ELEMS: usize = 1 << 14;

/// Converts a non-negative `f32` weight to `f64`, normalizing `-0.0` to `+0.0`
/// (preserving `+INF` and every positive finite value bit-for-bit) so `f64::min`
/// is strictly associative and commutative.
#[inline(always)]
fn weight_f64(w: f32) -> f64 {
    // Use an explicit zero check rather than `+ 0.0`, which LLVM can elide when
    // feeding directly into `f64::min` (`llvm.minnum`) in release builds.
    if w == 0.0 { 0.0 } else { f64::from(w) }
}

/// Cooperative cancellation latch ensuring `stop` is never invoked concurrently
/// by multiple Rayon threads while keeping hot-path polling to a relaxed load.
struct StopLatch<'a> {
    stop: &'a (dyn Fn() -> bool + Sync),
    stopped: AtomicBool,
    checking: AtomicBool,
}

impl<'a> StopLatch<'a> {
    #[inline]
    fn new(stop: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            stop,
            stopped: AtomicBool::new(false),
            checking: AtomicBool::new(false),
        }
    }

    #[inline]
    fn poll(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        if self.checking.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            struct Guard<'b>(&'b AtomicBool);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = Guard(&self.checking);
            if (self.stop)() {
                self.stopped.store(true, Ordering::Relaxed);
                return true;
            }
        }
        self.stopped.load(Ordering::Relaxed)
    }

    #[inline(always)]
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// Explicit stack frame for iterative post-order bottom-up traversal.
struct BottomUpFrame {
    sn: u32,
    cb_mark: usize,
    next_child: usize,
}

/// Finds `target` in sorted separator `sep`, using a branch-light linear scan
/// for short slices and binary search for longer ones.
#[inline(always)]
fn find_in_sep(sep: &[u32], target: u32) -> Option<usize> {
    if sep.len() <= 16 {
        sep.iter().position(|&v| v == target)
    } else {
        sep.binary_search(&target).ok()
    }
}

/// Maps `target` into a supernode's frontal set `[first..end] ++ sep`.
#[inline(always)]
fn find_in_frontal(first: u32, end: u32, sep: &[u32], target: u32) -> Option<usize> {
    if target >= first && target < end {
        Some((target - first) as usize)
    } else if target >= end {
        find_in_sep(sep, target).map(|pos| (end - first) as usize + pos)
    } else {
        None
    }
}

/// Result of mapping a child separator `u_c` into its parent's frontal indices
/// `[first..end] ++ sep` (of total order `f = (end - first) + sep.len()`).
enum ChildMap {
    /// `u_c` equals the exact suffix `F_S[base..f]`, so the entire child
    /// packed upper triangle maps 1-to-1 contiguously to `front[tri_row_start(f, base)..]`.
    ExactSuffix(usize),
    /// General index map written into `map[0..u_c.len()]`; `all_valid` is true
    /// whenever every vertex of `u_c` was found in strictly ascending order
    /// (always true for chordal hierarchies; false guards unvalidated inputs).
    Mapped { all_valid: bool },
}

/// Maps `u_c` (`u_c.len() >= 2`) into parent frontal indices `0..f`.
#[inline]
fn map_child_to_parent(first: u32, end: u32, sep: &[u32], f: usize, u_c: &[u32], map: &mut Vec<u32>) -> ChildMap {
    let m_c = u_c.len();
    let m = sep.len();
    let k = (end - first) as usize;

    // Fast path: check whether `u_c` is an exact suffix of `[first..end] ++ sep`.
    if m_c <= m {
        if u_c == &sep[m - m_c..] {
            return ChildMap::ExactSuffix(f - m_c);
        }
    } else {
        let inside = m_c - m;
        if inside <= k {
            let expected_start = end - inside as u32;
            if u_c[0] == expected_start && u_c[inside - 1] == end - 1 && &u_c[inside..] == sep {
                return ChildMap::ExactSuffix(k - inside);
            }
        }
    }

    map.clear();
    map.reserve(m_c);
    let mut all_valid = true;
    let mut prev: Option<u32> = None;

    let mut idx = 0;
    while idx < m_c && u_c[idx] < end {
        let u = u_c[idx];
        if u >= first {
            let pos = u - first;
            if prev.is_some_and(|p| pos <= p) {
                all_valid = false;
            }
            prev = Some(pos);
            map.push(pos);
        } else {
            all_valid = false;
            map.push(NONE);
        }
        idx += 1;
    }

    let rem = &u_c[idx..];
    if !rem.is_empty() {
        if rem.len() == m && rem == sep {
            for pos in k..f {
                let p = pos as u32;
                if prev.is_some_and(|pr| p <= pr) {
                    all_valid = false;
                }
                prev = Some(p);
                map.push(p);
            }
        } else if m > rem.len().saturating_mul(4) {
            let mut pos = 0usize;
            for &u in rem {
                pos += sep[pos..].partition_point(|&v| v < u);
                if pos < m && sep[pos] == u {
                    let mapped = (k + pos) as u32;
                    if prev.is_some_and(|pr| mapped <= pr) {
                        all_valid = false;
                    }
                    prev = Some(mapped);
                    map.push(mapped);
                    pos += 1;
                } else {
                    all_valid = false;
                    map.push(NONE);
                }
            }
        } else {
            let mut pos = 0usize;
            for &u in rem {
                while pos < m && sep[pos] < u {
                    pos += 1;
                }
                if pos < m && sep[pos] == u {
                    let mapped = (k + pos) as u32;
                    if prev.is_some_and(|pr| mapped <= pr) {
                        all_valid = false;
                    }
                    prev = Some(mapped);
                    map.push(mapped);
                    pos += 1;
                } else {
                    all_valid = false;
                    map.push(NONE);
                }
            }
        }
    }

    ChildMap::Mapped { all_valid }
}

/// Computes a balanced row midpoint `r_mid in (r_lo + 1 .. r_hi)` that splits
/// the packed upper-triangular rows `r_lo..r_hi` of an order-`f` matrix into
/// two slices with nearly equal element counts.
#[inline]
fn split_tri_row_mid(f: usize, r_lo: usize, r_hi: usize) -> usize {
    debug_assert!(r_hi - r_lo >= 2);
    let rem_lo = f - 1 - r_lo;
    let rem_hi = f - 1 - r_hi;
    let target = (rem_lo * (rem_lo + 1) + rem_hi * (rem_hi + 1)) / 4;
    let rem_mid = ((2.0 * target as f64).sqrt() as usize).clamp(rem_hi + 1, rem_lo - 1);
    f - 1 - rem_mid
}

/// Relaxes one row slice `dst` against a single pivot row `src` shifted by `c`.
#[inline(always)]
fn relax_row_1(dst: &mut [f64], c: f64, src: &[f64]) {
    if c != f64::INFINITY {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = d.min(c + s);
        }
    }
}

/// Relaxes one row slice `dst` against 4 finalized pivot rows in a single pass
/// over `dst`, cutting L2/L3 memory traffic by 4× when all 4 scalars are finite.
#[inline(always)]
fn relax_row_4(dst: &mut [f64], c: [f64; 4], s: [&[f64]; 4]) {
    let [c0, c1, c2, c3] = c;
    let [s0, s1, s2, s3] = s;
    if c0 != f64::INFINITY && c1 != f64::INFINITY && c2 != f64::INFINITY && c3 != f64::INFINITY {
        for ((((d, &a0), &a1), &a2), &a3) in dst.iter_mut().zip(s0).zip(s1).zip(s2).zip(s3) {
            *d = d.min(c0 + a0).min(c1 + a1).min(c2 + a2).min(c3 + a3);
        }
    } else {
        relax_row_1(dst, c0, s0);
        relax_row_1(dst, c1, s1);
        relax_row_1(dst, c2, s2);
        relax_row_1(dst, c3, s3);
    }
}

// ============================================================================
// Directed Bottom-Up Multifrontal Customization (`[f64; 2]` per arc)
// ============================================================================

struct DirectedCtx<'a> {
    h: &'a Hierarchy,
    j: &'a Junctions<'a>,
    weights: &'a [f32],
    junction: &'a [u32],
    tree: &'a SupernodeTree,
    w: &'a [[AtomicU64; 2]],
    heavy: usize,
    par_subtree_tris: u64,
    latch: &'a StopLatch<'a>,
}

#[derive(Default)]
struct DirectedScratch {
    cb_up: Vec<f64>,
    cb_dn: Vec<f64>,
    front_up: Vec<f64>,
    front_dn: Vec<f64>,
    map: Vec<u32>,
    frames: Vec<BottomUpFrame>,
}

struct DirectedCb {
    up: Vec<f64>,
    dn: Vec<f64>,
}

impl DirectedCb {
    #[inline]
    fn empty() -> Self {
        Self {
            up: Vec::new(),
            dn: Vec::new(),
        }
    }
}

/// Sequential trailing-matrix update for a single pivot `p` over rows `r_lo..r_hi`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn update_trailing_dir_1_seq(f: usize, p: usize, r_lo: usize, r_hi: usize, p_up: &[f64], p_dn: &[f64], mut slice_up: &mut [f64], mut slice_dn: &mut [f64]) {
    for r in r_lo..r_hi {
        let i_rel = r - (p + 1);
        let row_len = f - 1 - r;
        let (row_up, next_up) = slice_up.split_at_mut(row_len);
        let (row_dn, next_dn) = slice_dn.split_at_mut(row_len);
        slice_up = next_up;
        slice_dn = next_dn;
        relax_row_1(row_up, p_dn[i_rel], &p_up[i_rel + 1..]);
        relax_row_1(row_dn, p_up[i_rel], &p_dn[i_rel + 1..]);
    }
}

/// Parallel trailing-matrix update for a single pivot `p` via binary `rayon::join`.
#[allow(clippy::too_many_arguments)]
fn update_trailing_dir_1_par(
    f: usize,
    p: usize,
    r_lo: usize,
    r_hi: usize,
    p_up: &[f64],
    p_dn: &[f64],
    slice_up: &mut [f64],
    slice_dn: &mut [f64],
    min_elems: usize,
) {
    if r_hi - r_lo <= 1 || slice_up.len() <= min_elems {
        update_trailing_dir_1_seq(f, p, r_lo, r_hi, p_up, p_dn, slice_up, slice_dn);
        return;
    }
    let r_mid = split_tri_row_mid(f, r_lo, r_hi);
    let split = tri_row_start(f, r_mid) - tri_row_start(f, r_lo);
    let (lu, ru) = slice_up.split_at_mut(split);
    let (ld, rd) = slice_dn.split_at_mut(split);
    rayon::join(
        || update_trailing_dir_1_par(f, p, r_lo, r_mid, p_up, p_dn, lu, ld, min_elems),
        || update_trailing_dir_1_par(f, p, r_mid, r_hi, p_up, p_dn, ru, rd, min_elems),
    );
}

/// Sequential trailing-matrix update for a 4-pivot block `p..p+4` over rows `r_lo..r_hi`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn update_trailing_dir_4_seq(
    f: usize,
    p_base: usize,
    r_lo: usize,
    r_hi: usize,
    p_up: [&[f64]; 4],
    p_dn: [&[f64]; 4],
    mut slice_up: &mut [f64],
    mut slice_dn: &mut [f64],
) {
    for r in r_lo..r_hi {
        let i_rel = r - p_base;
        let row_len = f - 1 - r;
        let (row_up, next_up) = slice_up.split_at_mut(row_len);
        let (row_dn, next_dn) = slice_dn.split_at_mut(row_len);
        slice_up = next_up;
        slice_dn = next_dn;
        let next = i_rel + 1;
        relax_row_4(
            row_up,
            [p_dn[0][i_rel], p_dn[1][i_rel], p_dn[2][i_rel], p_dn[3][i_rel]],
            [&p_up[0][next..], &p_up[1][next..], &p_up[2][next..], &p_up[3][next..]],
        );
        relax_row_4(
            row_dn,
            [p_up[0][i_rel], p_up[1][i_rel], p_up[2][i_rel], p_up[3][i_rel]],
            [&p_dn[0][next..], &p_dn[1][next..], &p_dn[2][next..], &p_dn[3][next..]],
        );
    }
}

/// Parallel trailing-matrix update for a 4-pivot block via binary `rayon::join`.
#[allow(clippy::too_many_arguments)]
fn update_trailing_dir_4_par(
    f: usize,
    p_base: usize,
    r_lo: usize,
    r_hi: usize,
    p_up: [&[f64]; 4],
    p_dn: [&[f64]; 4],
    slice_up: &mut [f64],
    slice_dn: &mut [f64],
    min_elems: usize,
) {
    if r_hi - r_lo <= 1 || slice_up.len() <= min_elems {
        update_trailing_dir_4_seq(f, p_base, r_lo, r_hi, p_up, p_dn, slice_up, slice_dn);
        return;
    }
    let r_mid = split_tri_row_mid(f, r_lo, r_hi);
    let split = tri_row_start(f, r_mid) - tri_row_start(f, r_lo);
    let (lu, ru) = slice_up.split_at_mut(split);
    let (ld, rd) = slice_dn.split_at_mut(split);
    rayon::join(
        || update_trailing_dir_4_par(f, p_base, r_lo, r_mid, p_up, p_dn, lu, ld, min_elems),
        || update_trailing_dir_4_par(f, p_base, r_mid, r_hi, p_up, p_dn, ru, rd, min_elems),
    );
}

/// Eliminates pivots `0..k` inside a dense packed upper-triangular frontal
/// matrix of order `f` (`up` and `dn`). Returns `false` if cancelled.
fn eliminate_directed(f: usize, k: usize, front_up: &mut [f64], front_dn: &mut [f64], heavy: usize, latch: &StopLatch<'_>) -> bool {
    let mut p = 0usize;
    while p < k {
        let p_len = f - 1 - p;
        if p_len < 2 {
            break;
        }
        if f >= 64 && latch.poll() {
            return false;
        }
        if p + 4 <= k && p_len >= 6 {
            let off0 = tri_row_start(f, p);
            let l0 = p_len;
            let off1 = off0 + l0;
            let l1 = l0 - 1;
            let off2 = off1 + l1;
            let l2 = l1 - 1;
            let off3 = off2 + l2;
            let l3 = l2 - 1;
            let off4 = off3 + l3;

            // Panel update among pivots p, p+1, p+2, p+3 (stays in L1 cache).
            {
                let (head_u, tail_u) = front_up[off0..off4].split_at_mut(l0);
                let (head_d, tail_d) = front_dn[off0..off4].split_at_mut(l0);
                let (r1u, r23u) = tail_u.split_at_mut(l1);
                let (r1d, r23d) = tail_d.split_at_mut(l1);
                let (r2u, r3u) = r23u.split_at_mut(l2);
                let (r2d, r3d) = r23d.split_at_mut(l2);

                relax_row_1(r1u, head_d[0], &head_u[1..]);
                relax_row_1(r1d, head_u[0], &head_d[1..]);
                relax_row_1(r2u, head_d[1], &head_u[2..]);
                relax_row_1(r2d, head_u[1], &head_d[2..]);
                relax_row_1(r3u, head_d[2], &head_u[3..]);
                relax_row_1(r3d, head_u[2], &head_d[3..]);

                relax_row_1(r2u, r1d[0], &r1u[1..]);
                relax_row_1(r2d, r1u[0], &r1d[1..]);
                relax_row_1(r3u, r1d[1], &r1u[2..]);
                relax_row_1(r3d, r1u[1], &r1d[2..]);

                relax_row_1(r3u, r2d[0], &r2u[1..]);
                relax_row_1(r3d, r2u[0], &r2d[1..]);
            }

            // All 4 pivot rows are now finalized; relax trailing rows p+4..f-1.
            let (panel_u, rest_u) = front_up.split_at_mut(off4);
            let (panel_d, rest_d) = front_dn.split_at_mut(off4);
            let p_up = [
                &panel_u[off0 + 3..off1],
                &panel_u[off1 + 2..off2],
                &panel_u[off2 + 1..off3],
                &panel_u[off3..off4],
            ];
            let p_dn = [
                &panel_d[off0 + 3..off1],
                &panel_d[off1 + 2..off2],
                &panel_d[off2 + 1..off3],
                &panel_d[off3..off4],
            ];
            let r_lo = p + 4;
            let r_hi = f - 1;
            if r_lo < r_hi {
                let work = rest_u.len().saturating_mul(4);
                if work >= heavy && r_hi - r_lo >= 2 {
                    let min_elems = if heavy == 0 { 1 } else { PAR_FRONT_CHUNK_ELEMS };
                    update_trailing_dir_4_par(f, r_lo, r_lo, r_hi, p_up, p_dn, rest_u, rest_d, min_elems);
                } else {
                    update_trailing_dir_4_seq(f, r_lo, r_lo, r_hi, p_up, p_dn, rest_u, rest_d);
                }
            }
            p += 4;
        } else {
            let p_off = tri_row_start(f, p);
            let split = p_off + p_len;
            let (left_u, rest_u) = front_up.split_at_mut(split);
            let (left_d, rest_d) = front_dn.split_at_mut(split);
            let p_up = &left_u[p_off..split];
            let p_dn = &left_d[p_off..split];
            let r_lo = p + 1;
            let r_hi = f - 1;
            if rest_u.len() >= heavy && r_hi - r_lo >= 2 {
                let min_elems = if heavy == 0 { 1 } else { PAR_FRONT_CHUNK_ELEMS };
                update_trailing_dir_1_par(f, p, r_lo, r_hi, p_up, p_dn, rest_u, rest_d, min_elems);
            } else {
                update_trailing_dir_1_seq(f, p, r_lo, r_hi, p_up, p_dn, rest_u, rest_d);
            }
            p += 1;
        }
    }
    true
}

/// Scatters a child's packed upper-triangular directed contribution block into
/// its parent's packed upper-triangular frontal matrix.
#[allow(clippy::too_many_arguments)]
fn scatter_directed(
    first: u32,
    end: u32,
    sep: &[u32],
    f: usize,
    u_c: &[u32],
    cb_up: &[f64],
    cb_dn: &[f64],
    front_up: &mut [f64],
    front_dn: &mut [f64],
    map: &mut Vec<u32>,
) {
    let m_c = u_c.len();
    if m_c < 2 {
        return;
    }
    if m_c == 2 {
        if let (Some(fa), Some(fb)) = (find_in_frontal(first, end, sep, u_c[0]), find_in_frontal(first, end, sep, u_c[1]))
            && fa < fb
        {
            let idx = tri_row_start(f, fa) + (fb - fa - 1);
            front_up[idx] = front_up[idx].min(cb_up[0]);
            front_dn[idx] = front_dn[idx].min(cb_dn[0]);
        }
        return;
    }
    match map_child_to_parent(first, end, sep, f, u_c, map) {
        ChildMap::ExactSuffix(base) => {
            let dst_off = tri_row_start(f, base);
            for (d, &s) in front_up[dst_off..].iter_mut().zip(cb_up) {
                *d = d.min(s);
            }
            for (d, &s) in front_dn[dst_off..].iter_mut().zip(cb_dn) {
                *d = d.min(s);
            }
        }
        ChildMap::Mapped { all_valid: true } => {
            let mut src_off = 0usize;
            for a in 0..m_c - 1 {
                let fa = map[a] as usize;
                let row_len = m_c - 1 - a;
                let dst_off = tri_row_start(f, fa);
                let dst_u = &mut front_up[dst_off..];
                let dst_d = &mut front_dn[dst_off..];
                let src_u = &cb_up[src_off..src_off + row_len];
                let src_d = &cb_dn[src_off..src_off + row_len];
                src_off += row_len;
                for ((&fb, &su), &sd) in map[a + 1..m_c].iter().zip(src_u).zip(src_d) {
                    let col = fb as usize - fa - 1;
                    dst_u[col] = dst_u[col].min(su);
                    dst_d[col] = dst_d[col].min(sd);
                }
            }
        }
        ChildMap::Mapped { all_valid: false } => {
            let mut src_off = 0usize;
            for a in 0..m_c - 1 {
                let row_len = m_c - 1 - a;
                let fa = map[a];
                let src_u = &cb_up[src_off..src_off + row_len];
                let src_d = &cb_dn[src_off..src_off + row_len];
                src_off += row_len;
                if fa == NONE {
                    continue;
                }
                let fa = fa as usize;
                let dst_off = tri_row_start(f, fa);
                let dst_u = &mut front_up[dst_off..];
                let dst_d = &mut front_dn[dst_off..];
                for ((&fb, &su), &sd) in map[a + 1..m_c].iter().zip(src_u).zip(src_d) {
                    if fb != NONE && (fb as usize) > fa {
                        let col = fb as usize - fa - 1;
                        dst_u[col] = dst_u[col].min(su);
                        dst_d[col] = dst_d[col].min(sd);
                    }
                }
            }
        }
    }
}

/// Seeds original directed graph stretches leaving ranks `first..end` into `sn`'s frontal matrix.
#[inline]
fn seed_directed_frontal(ctx: &DirectedCtx<'_>, first: u32, end: u32, sep: &[u32], f: usize, front_up: &mut [f64], front_dn: &mut [f64]) {
    let k = (end - first) as usize;
    for p in 0..k {
        let x = first + p as u32;
        let row_off = tri_row_start(f, p);
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let col_rel = if r < end {
                    (r - x - 1) as usize
                } else {
                    (end - x - 1) as usize + find_in_sep(sep, r).expect("a stretch missing from the hierarchy")
                };
                let idx = row_off + col_rel;
                front_up[idx] = front_up[idx].min(weight_f64(ctx.weights[de as usize]));
                front_dn[idx] = front_dn[idx].min(weight_f64(ctx.weights[(de ^ 1) as usize]));
            }
        }
    }
}

/// Stores finalized arcs `0..split` of supernode `sn` into `ctx.w`.
#[inline]
fn store_directed_arcs(ctx: &DirectedCtx<'_>, first: u32, split: usize, front_up: &[f64], front_dn: &[f64]) {
    let arc_lo = ctx.h.up_first[first as usize] as usize;
    for ((dst, &u), &d) in ctx.w[arc_lo..arc_lo + split].iter().zip(&front_up[..split]).zip(&front_dn[..split]) {
        dst[0].store(u.to_bits(), Ordering::Relaxed);
        dst[1].store(d.to_bits(), Ordering::Relaxed);
    }
}

/// Evaluates a leaf supernode (`children.is_empty()`), pushing its contribution
/// block onto `scratch.cb_up`/`scratch.cb_dn` if `has_parent && m >= 2`.
#[inline]
fn eval_directed_leaf(ctx: &DirectedCtx<'_>, sn: u32, scratch: &mut DirectedScratch, tick: &mut u32) -> bool {
    *tick = tick.wrapping_add(1);
    if (*tick & 255) == 0 && ctx.latch.poll() {
        return false;
    }

    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let has_parent = ctx.tree.parent(sn) != NONE;

    if k == 1 && m == 0 {
        return true;
    }

    if k == 1 && m == 1 {
        let x = first;
        let p = sep[0];
        let mut u0 = f64::INFINITY;
        let mut d0 = f64::INFINITY;
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                assert_eq!(r, p, "a stretch missing from the hierarchy");
                u0 = u0.min(weight_f64(ctx.weights[de as usize]));
                d0 = d0.min(weight_f64(ctx.weights[(de ^ 1) as usize]));
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        ctx.w[arc_lo][0].store(u0.to_bits(), Ordering::Relaxed);
        ctx.w[arc_lo][1].store(d0.to_bits(), Ordering::Relaxed);
        return true;
    }

    if k == 1 && m <= 16 {
        let x = first;
        let mut own_u = [f64::INFINITY; 16];
        let mut own_d = [f64::INFINITY; 16];
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let pos = find_in_sep(sep, r).expect("a stretch missing from the hierarchy");
                own_u[pos] = own_u[pos].min(weight_f64(ctx.weights[de as usize]));
                own_d[pos] = own_d[pos].min(weight_f64(ctx.weights[(de ^ 1) as usize]));
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        for i in 0..m {
            ctx.w[arc_lo + i][0].store(own_u[i].to_bits(), Ordering::Relaxed);
            ctx.w[arc_lo + i][1].store(own_d[i].to_bits(), Ordering::Relaxed);
        }
        if has_parent {
            let clen = tri_len(m);
            scratch.cb_up.reserve(clen);
            scratch.cb_dn.reserve(clen);
            for i in 0..m - 1 {
                let di = own_d[i];
                let ui = own_u[i];
                for jj in i + 1..m {
                    scratch.cb_up.push(di + own_u[jj]);
                    scratch.cb_dn.push(ui + own_d[jj]);
                }
            }
        }
        return true;
    }

    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    scratch.front_up.clear();
    scratch.front_up.resize(tlen, f64::INFINITY);
    scratch.front_dn.clear();
    scratch.front_dn.resize(tlen, f64::INFINITY);
    seed_directed_frontal(ctx, first, end, sep, f, &mut scratch.front_up, &mut scratch.front_dn);

    if !eliminate_directed(f, k, &mut scratch.front_up, &mut scratch.front_dn, ctx.heavy, ctx.latch) {
        return false;
    }
    store_directed_arcs(ctx, first, split, &scratch.front_up, &scratch.front_dn);

    if has_parent && split < tlen {
        scratch.cb_up.extend_from_slice(&scratch.front_up[split..tlen]);
        scratch.cb_dn.extend_from_slice(&scratch.front_dn[split..tlen]);
    }
    true
}

/// Finishes an internal supernode once all of its children have pushed their
/// contribution blocks onto `scratch.cb_up[cb_mark..]`.
#[inline]
fn finish_directed_internal(ctx: &DirectedCtx<'_>, sn: u32, cb_mark: usize, scratch: &mut DirectedScratch, tick: &mut u32) -> bool {
    *tick = tick.wrapping_add(1);
    if (*tick & 255) == 0 && ctx.latch.poll() {
        return false;
    }

    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    if k == 1 && m == 0 {
        scratch.cb_up.truncate(cb_mark);
        scratch.cb_dn.truncate(cb_mark);
        return true;
    }

    if k == 1 && m == 1 {
        let x = first;
        let p = sep[0];
        let mut u0 = f64::INFINITY;
        let mut d0 = f64::INFINITY;
        let mut cursor = cb_mark;
        for &c in children {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            let clen = tri_len(u_c.len());
            if clen > 0 {
                if u_c.len() == 2 && u_c[0] == x && u_c[1] == p {
                    u0 = u0.min(scratch.cb_up[cursor]);
                    d0 = d0.min(scratch.cb_dn[cursor]);
                }
                cursor += clen;
            }
        }
        scratch.cb_up.truncate(cb_mark);
        scratch.cb_dn.truncate(cb_mark);
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                assert_eq!(r, p, "a stretch missing from the hierarchy");
                u0 = u0.min(weight_f64(ctx.weights[de as usize]));
                d0 = d0.min(weight_f64(ctx.weights[(de ^ 1) as usize]));
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        ctx.w[arc_lo][0].store(u0.to_bits(), Ordering::Relaxed);
        ctx.w[arc_lo][1].store(d0.to_bits(), Ordering::Relaxed);
        return true;
    }

    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    scratch.front_up.clear();
    scratch.front_up.resize(tlen, f64::INFINITY);
    scratch.front_dn.clear();
    scratch.front_dn.resize(tlen, f64::INFINITY);

    seed_directed_frontal(ctx, first, end, sep, f, &mut scratch.front_up, &mut scratch.front_dn);

    let mut cursor = cb_mark;
    for &c in children {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        let clen = tri_len(u_c.len());
        if clen > 0 {
            scatter_directed(
                first,
                end,
                sep,
                f,
                u_c,
                &scratch.cb_up[cursor..cursor + clen],
                &scratch.cb_dn[cursor..cursor + clen],
                &mut scratch.front_up,
                &mut scratch.front_dn,
                &mut scratch.map,
            );
            cursor += clen;
        }
    }
    debug_assert_eq!(cursor, scratch.cb_up.len());
    scratch.cb_up.truncate(cb_mark);
    scratch.cb_dn.truncate(cb_mark);

    if !eliminate_directed(f, k, &mut scratch.front_up, &mut scratch.front_dn, ctx.heavy, ctx.latch) {
        return false;
    }
    store_directed_arcs(ctx, first, split, &scratch.front_up, &scratch.front_dn);

    if has_parent && split < tlen {
        scratch.cb_up.extend_from_slice(&scratch.front_up[split..tlen]);
        scratch.cb_dn.extend_from_slice(&scratch.front_dn[split..tlen]);
    }
    true
}

/// Evaluates `root_sn`'s entire subtree sequentially using an explicit heap DFS
/// stack (O(1) OS call stack frames at any tree depth), appending `root_sn`'s
/// contribution block onto `scratch.cb_up`/`scratch.cb_dn`.
fn eval_directed_seq(ctx: &DirectedCtx<'_>, root_sn: u32, scratch: &mut DirectedScratch, tick: &mut u32) -> bool {
    if ctx.tree.children(root_sn).is_empty() {
        return eval_directed_leaf(ctx, root_sn, scratch, tick);
    }
    scratch.frames.clear();
    scratch.frames.push(BottomUpFrame {
        sn: root_sn,
        cb_mark: scratch.cb_up.len(),
        next_child: 0,
    });
    while let Some(frame) = scratch.frames.last_mut() {
        let sn = frame.sn;
        let children = ctx.tree.children(sn);
        if frame.next_child < children.len() {
            let c = children[frame.next_child];
            frame.next_child += 1;
            if ctx.tree.children(c).is_empty() {
                if !eval_directed_leaf(ctx, c, scratch, tick) {
                    return false;
                }
            } else {
                let mark = scratch.cb_up.len();
                scratch.frames.push(BottomUpFrame {
                    sn: c,
                    cb_mark: mark,
                    next_child: 0,
                });
            }
        } else {
            let frame = scratch.frames.pop().unwrap();
            if !finish_directed_internal(ctx, frame.sn, frame.cb_mark, scratch, tick) {
                return false;
            }
        }
    }
    true
}

/// Evaluates one spine supernode whose sole heavy child `children[0]` already
/// produced `heavy0_cb`, using reusable `scratch` to avoid per-node allocations
/// along deep single-child spines.
fn finish_directed_spine_node(ctx: &DirectedCtx<'_>, sn: u32, heavy0_cb: DirectedCb, scratch: &mut DirectedScratch, tick: &mut u32) -> Option<DirectedCb> {
    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    scratch.cb_up.clear();
    scratch.cb_dn.clear();
    for &c in &children[1..] {
        if !eval_directed_seq(ctx, c, scratch, tick) {
            return None;
        }
    }

    scratch.front_up.clear();
    scratch.front_up.resize(tlen, f64::INFINITY);
    scratch.front_dn.clear();
    scratch.front_dn.resize(tlen, f64::INFINITY);

    seed_directed_frontal(ctx, first, end, sep, f, &mut scratch.front_up, &mut scratch.front_dn);

    if !heavy0_cb.up.is_empty() {
        let u_c0 = ctx.h.up(ctx.tree.last_rank(children[0]));
        scatter_directed(
            first,
            end,
            sep,
            f,
            u_c0,
            &heavy0_cb.up,
            &heavy0_cb.dn,
            &mut scratch.front_up,
            &mut scratch.front_dn,
            &mut scratch.map,
        );
    }
    drop(heavy0_cb);

    let mut cursor = 0usize;
    for &c in &children[1..] {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        let clen = tri_len(u_c.len());
        if clen > 0 {
            scatter_directed(
                first,
                end,
                sep,
                f,
                u_c,
                &scratch.cb_up[cursor..cursor + clen],
                &scratch.cb_dn[cursor..cursor + clen],
                &mut scratch.front_up,
                &mut scratch.front_dn,
                &mut scratch.map,
            );
            cursor += clen;
        }
    }
    scratch.cb_up.clear();
    scratch.cb_dn.clear();

    if !eliminate_directed(f, k, &mut scratch.front_up, &mut scratch.front_dn, ctx.heavy, ctx.latch) {
        return None;
    }
    store_directed_arcs(ctx, first, split, &scratch.front_up, &scratch.front_dn);

    if has_parent && split < tlen {
        Some(DirectedCb {
            up: scratch.front_up[split..tlen].to_vec(),
            dn: scratch.front_dn[split..tlen].to_vec(),
        })
    } else {
        Some(DirectedCb::empty())
    }
}

/// Forks parallel children of `sn` (`n_heavy` heavy children, possibly plus
/// light children) at recursion depth `par_depth`, then assembles and eliminates `sn`.
fn eval_directed_par_fork(ctx: &DirectedCtx<'_>, sn: u32, n_heavy: usize, par_depth: u32) -> Option<DirectedCb> {
    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    let heavy_children = &children[..n_heavy];
    let light_children = &children[n_heavy..];
    let next_depth = par_depth + 1;

    let eval_light = || -> Option<DirectedScratch> {
        let mut scratch = DirectedScratch::default();
        let mut tick = 0u32;
        for &c in light_children {
            if !eval_directed_seq(ctx, c, &mut scratch, &mut tick) {
                return None;
            }
        }
        Some(scratch)
    };

    let (heavy_cbs, light_scratch): (Vec<DirectedCb>, Option<DirectedScratch>) = match (n_heavy, light_children.is_empty()) {
        (0, true) => (Vec::new(), None),
        (0, false) => (Vec::new(), Some(eval_light()?)),
        (1, true) => (vec![eval_directed_par(ctx, heavy_children[0], next_depth)?], None),
        (1, false) => {
            let (h0, ls) = rayon::join(|| eval_directed_par(ctx, heavy_children[0], next_depth), eval_light);
            (vec![h0?], Some(ls?))
        }
        (2, true) => {
            let (h0, h1) = rayon::join(
                || eval_directed_par(ctx, heavy_children[0], next_depth),
                || eval_directed_par(ctx, heavy_children[1], next_depth),
            );
            (vec![h0?, h1?], None)
        }
        (2, false) => {
            let ((h0, h1), ls) = rayon::join(
                || {
                    rayon::join(
                        || eval_directed_par(ctx, heavy_children[0], next_depth),
                        || eval_directed_par(ctx, heavy_children[1], next_depth),
                    )
                },
                eval_light,
            );
            (vec![h0?, h1?], Some(ls?))
        }
        (_, true) => {
            let cbs = heavy_children
                .par_iter()
                .map(|&c| eval_directed_par(ctx, c, next_depth))
                .collect::<Option<Vec<_>>>()?;
            (cbs, None)
        }
        (_, false) => {
            let (cbs, ls) = rayon::join(
                || {
                    heavy_children
                        .par_iter()
                        .map(|&c| eval_directed_par(ctx, c, next_depth))
                        .collect::<Option<Vec<_>>>()
                },
                eval_light,
            );
            (cbs?, Some(ls?))
        }
    };

    if ctx.latch.is_stopped() {
        return None;
    }

    let mut front_up = vec![f64::INFINITY; tlen];
    let mut front_dn = vec![f64::INFINITY; tlen];
    let mut map = Vec::new();

    seed_directed_frontal(ctx, first, end, sep, f, &mut front_up, &mut front_dn);

    for (&c, cb) in heavy_children.iter().zip(heavy_cbs) {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        if !cb.up.is_empty() {
            scatter_directed(first, end, sep, f, u_c, &cb.up, &cb.dn, &mut front_up, &mut front_dn, &mut map);
        }
        drop(cb);
    }
    if let Some(ls) = light_scratch {
        let mut cursor = 0usize;
        for &c in light_children {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            let clen = tri_len(u_c.len());
            if clen > 0 {
                scatter_directed(
                    first,
                    end,
                    sep,
                    f,
                    u_c,
                    &ls.cb_up[cursor..cursor + clen],
                    &ls.cb_dn[cursor..cursor + clen],
                    &mut front_up,
                    &mut front_dn,
                    &mut map,
                );
                cursor += clen;
            }
        }
    }

    if !eliminate_directed(f, k, &mut front_up, &mut front_dn, ctx.heavy, ctx.latch) {
        return None;
    }
    store_directed_arcs(ctx, first, split, &front_up, &front_dn);

    if has_parent && split < tlen {
        Some(DirectedCb {
            up: front_up[split..tlen].to_vec(),
            dn: front_dn[split..tlen].to_vec(),
        })
    } else {
        Some(DirectedCb::empty())
    }
}

/// Evaluates `start_sn`'s subtree in parallel across heavy branches while
/// iteratively unrolling single-heavy-child spines and bounding recursion depth
/// at `MAX_PAR_DEPTH`.
fn eval_directed_par(ctx: &DirectedCtx<'_>, start_sn: u32, par_depth: u32) -> Option<DirectedCb> {
    let mut spine: Vec<u32> = Vec::new();
    let mut cur = start_sn;
    let mut cur_cb = loop {
        if ctx.latch.poll() {
            return None;
        }
        if par_depth >= MAX_PAR_DEPTH || ctx.tree.subtree_tris(cur) < ctx.par_subtree_tris {
            let mut scratch = DirectedScratch::default();
            let mut tick = 0u32;
            if !eval_directed_seq(ctx, cur, &mut scratch, &mut tick) {
                return None;
            }
            break DirectedCb {
                up: scratch.cb_up,
                dn: scratch.cb_dn,
            };
        }
        let children = ctx.tree.children(cur);
        let n_heavy = children.partition_point(|&c| ctx.tree.subtree_tris(c) >= ctx.par_subtree_tris);
        if n_heavy == 1 {
            let light_tris: u64 = children[1..].iter().map(|&c| ctx.tree.subtree_tris(c)).sum();
            if children.len() == 1 || light_tris < ctx.par_subtree_tris {
                spine.push(cur);
                cur = children[0];
                continue;
            }
        }
        break eval_directed_par_fork(ctx, cur, n_heavy, par_depth)?;
    };

    if !spine.is_empty() {
        let mut scratch = DirectedScratch::default();
        let mut tick = 0u32;
        while let Some(sn) = spine.pop() {
            tick = tick.wrapping_add(1);
            if (tick & 255) == 0 && ctx.latch.poll() {
                return None;
            }
            cur_cb = finish_directed_spine_node(ctx, sn, cur_cb, &mut scratch, &mut tick)?;
        }
    }
    Some(cur_cb)
}

/// Multifrontal bottom-up directed basic customization (`[f64; 2]` per arc).
#[allow(clippy::too_many_arguments)]
pub(crate) fn basic_directed(
    h: &Hierarchy,
    j: &Junctions<'_>,
    weights: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[AtomicU64; 2]>> {
    basic_directed_inner(h, j, weights, junction, tree, heavy, PAR_SUBTREE_TRIS, stop)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn basic_directed_with_par(
    h: &Hierarchy,
    j: &Junctions<'_>,
    weights: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[AtomicU64; 2]>> {
    basic_directed_inner(h, j, weights, junction, tree, heavy, par_subtree_tris, stop)
}

#[allow(clippy::too_many_arguments)]
fn basic_directed_inner(
    h: &Hierarchy,
    j: &Junctions<'_>,
    weights: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<[AtomicU64; 2]>> {
    let n = h.n_states();
    assert_eq!(n, j.n_junctions(), "a hierarchy of {n} for {} junctions", j.n_junctions());
    assert_eq!(weights.len(), j.n_stretches() * 2);
    assert_eq!(junction.len(), n, "topology prep size mismatch");
    assert_eq!(tree.n_ranks(), n, "topology prep supernode mismatch");

    let latch = StopLatch::new(stop);
    if latch.poll() {
        return None;
    }

    let n_arcs = h.n_arcs();
    assert_eq!(h.up_first[n] as usize, n_arcs, "hierarchy up_first bounds mismatch");
    let inf = f64::INFINITY.to_bits();
    let w: Vec<[AtomicU64; 2]> = (0..n_arcs).into_par_iter().map(|_| [AtomicU64::new(inf), AtomicU64::new(inf)]).collect();
    if tree.is_empty() {
        return Some(w);
    }

    let ctx = DirectedCtx {
        h,
        j,
        weights,
        junction,
        tree,
        w: &w,
        heavy,
        par_subtree_tris,
        latch: &latch,
    };

    let roots = tree.roots();
    let n_heavy = roots.partition_point(|&r| tree.subtree_tris(r) >= par_subtree_tris);
    let heavy_roots = &roots[..n_heavy];
    let light_roots = &roots[n_heavy..];

    let run_heavy = || -> bool {
        if heavy_roots.len() == 1 {
            eval_directed_par(&ctx, heavy_roots[0], 0).is_some()
        } else {
            heavy_roots.par_iter().all(|&r| eval_directed_par(&ctx, r, 0).is_some())
        }
    };
    let run_light = || -> bool {
        if light_roots.is_empty() {
            return true;
        }
        light_roots.par_chunks(256).all(|chunk| {
            let mut scratch = DirectedScratch::default();
            let mut tick = 0u32;
            for &r in chunk {
                scratch.cb_up.clear();
                scratch.cb_dn.clear();
                if !eval_directed_seq(&ctx, r, &mut scratch, &mut tick) {
                    return false;
                }
            }
            true
        })
    };

    let (ok_h, ok_l) = match (heavy_roots.is_empty(), light_roots.is_empty()) {
        (true, true) => (true, true),
        (false, true) => (run_heavy(), true),
        (true, false) => (true, run_light()),
        (false, false) => rayon::join(run_heavy, run_light),
    };
    if !(ok_h && ok_l) || latch.is_stopped() {
        return None;
    }
    Some(w)
}

// ============================================================================
// Symmetric Bottom-Up Multifrontal Customization (`f64` per arc, `SWDIST01`)
// ============================================================================

struct SymmetricCtx<'a> {
    h: &'a Hierarchy,
    j: &'a Junctions<'a>,
    stretch_len: &'a [f32],
    junction: &'a [u32],
    tree: &'a SupernodeTree,
    w: &'a [AtomicU64],
    heavy: usize,
    par_subtree_tris: u64,
    latch: &'a StopLatch<'a>,
}

#[derive(Default)]
struct SymmetricScratch {
    cb: Vec<f64>,
    front: Vec<f64>,
    map: Vec<u32>,
    frames: Vec<BottomUpFrame>,
}

#[inline]
fn update_trailing_sym_1_seq(f: usize, p: usize, r_lo: usize, r_hi: usize, p_row: &[f64], mut slice: &mut [f64]) {
    for r in r_lo..r_hi {
        let i_rel = r - (p + 1);
        let row_len = f - 1 - r;
        let (row, next) = slice.split_at_mut(row_len);
        slice = next;
        relax_row_1(row, p_row[i_rel], &p_row[i_rel + 1..]);
    }
}

fn update_trailing_sym_1_par(f: usize, p: usize, r_lo: usize, r_hi: usize, p_row: &[f64], slice: &mut [f64], min_elems: usize) {
    if r_hi - r_lo <= 1 || slice.len() <= min_elems {
        update_trailing_sym_1_seq(f, p, r_lo, r_hi, p_row, slice);
        return;
    }
    let r_mid = split_tri_row_mid(f, r_lo, r_hi);
    let split = tri_row_start(f, r_mid) - tri_row_start(f, r_lo);
    let (l, r) = slice.split_at_mut(split);
    rayon::join(
        || update_trailing_sym_1_par(f, p, r_lo, r_mid, p_row, l, min_elems),
        || update_trailing_sym_1_par(f, p, r_mid, r_hi, p_row, r, min_elems),
    );
}

#[inline]
fn update_trailing_sym_4_seq(f: usize, p_base: usize, r_lo: usize, r_hi: usize, p_rows: [&[f64]; 4], mut slice: &mut [f64]) {
    for r in r_lo..r_hi {
        let i_rel = r - p_base;
        let row_len = f - 1 - r;
        let (row, next) = slice.split_at_mut(row_len);
        slice = next;
        let next_idx = i_rel + 1;
        relax_row_4(
            row,
            [p_rows[0][i_rel], p_rows[1][i_rel], p_rows[2][i_rel], p_rows[3][i_rel]],
            [&p_rows[0][next_idx..], &p_rows[1][next_idx..], &p_rows[2][next_idx..], &p_rows[3][next_idx..]],
        );
    }
}

fn update_trailing_sym_4_par(f: usize, p_base: usize, r_lo: usize, r_hi: usize, p_rows: [&[f64]; 4], slice: &mut [f64], min_elems: usize) {
    if r_hi - r_lo <= 1 || slice.len() <= min_elems {
        update_trailing_sym_4_seq(f, p_base, r_lo, r_hi, p_rows, slice);
        return;
    }
    let r_mid = split_tri_row_mid(f, r_lo, r_hi);
    let split = tri_row_start(f, r_mid) - tri_row_start(f, r_lo);
    let (l, r) = slice.split_at_mut(split);
    rayon::join(
        || update_trailing_sym_4_par(f, p_base, r_lo, r_mid, p_rows, l, min_elems),
        || update_trailing_sym_4_par(f, p_base, r_mid, r_hi, p_rows, r, min_elems),
    );
}

fn eliminate_symmetric(f: usize, k: usize, front: &mut [f64], heavy: usize, latch: &StopLatch<'_>) -> bool {
    let mut p = 0usize;
    while p < k {
        let p_len = f - 1 - p;
        if p_len < 2 {
            break;
        }
        if f >= 64 && latch.poll() {
            return false;
        }
        if p + 4 <= k && p_len >= 6 {
            let off0 = tri_row_start(f, p);
            let l0 = p_len;
            let off1 = off0 + l0;
            let l1 = l0 - 1;
            let off2 = off1 + l1;
            let l2 = l1 - 1;
            let off3 = off2 + l2;
            let l3 = l2 - 1;
            let off4 = off3 + l3;

            {
                let (head, tail) = front[off0..off4].split_at_mut(l0);
                let (r1, r23) = tail.split_at_mut(l1);
                let (r2, r3) = r23.split_at_mut(l2);

                relax_row_1(r1, head[0], &head[1..]);
                relax_row_1(r2, head[1], &head[2..]);
                relax_row_1(r3, head[2], &head[3..]);

                relax_row_1(r2, r1[0], &r1[1..]);
                relax_row_1(r3, r1[1], &r1[2..]);

                relax_row_1(r3, r2[0], &r2[1..]);
            }

            let (panel, rest) = front.split_at_mut(off4);
            let p_rows = [&panel[off0 + 3..off1], &panel[off1 + 2..off2], &panel[off2 + 1..off3], &panel[off3..off4]];
            let r_lo = p + 4;
            let r_hi = f - 1;
            if r_lo < r_hi {
                let work = rest.len().saturating_mul(4);
                if work >= heavy && r_hi - r_lo >= 2 {
                    let min_elems = if heavy == 0 { 1 } else { PAR_FRONT_CHUNK_ELEMS };
                    update_trailing_sym_4_par(f, r_lo, r_lo, r_hi, p_rows, rest, min_elems);
                } else {
                    update_trailing_sym_4_seq(f, r_lo, r_lo, r_hi, p_rows, rest);
                }
            }
            p += 4;
        } else {
            let p_off = tri_row_start(f, p);
            let split = p_off + p_len;
            let (left, rest) = front.split_at_mut(split);
            let p_row = &left[p_off..split];
            let r_lo = p + 1;
            let r_hi = f - 1;
            if rest.len() >= heavy && r_hi - r_lo >= 2 {
                let min_elems = if heavy == 0 { 1 } else { PAR_FRONT_CHUNK_ELEMS };
                update_trailing_sym_1_par(f, p, r_lo, r_hi, p_row, rest, min_elems);
            } else {
                update_trailing_sym_1_seq(f, p, r_lo, r_hi, p_row, rest);
            }
            p += 1;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn scatter_symmetric(first: u32, end: u32, sep: &[u32], f: usize, u_c: &[u32], cb: &[f64], front: &mut [f64], map: &mut Vec<u32>) {
    let m_c = u_c.len();
    if m_c < 2 {
        return;
    }
    if m_c == 2 {
        if let (Some(fa), Some(fb)) = (find_in_frontal(first, end, sep, u_c[0]), find_in_frontal(first, end, sep, u_c[1]))
            && fa < fb
        {
            let idx = tri_row_start(f, fa) + (fb - fa - 1);
            front[idx] = front[idx].min(cb[0]);
        }
        return;
    }
    match map_child_to_parent(first, end, sep, f, u_c, map) {
        ChildMap::ExactSuffix(base) => {
            let dst_off = tri_row_start(f, base);
            for (d, &s) in front[dst_off..].iter_mut().zip(cb) {
                *d = d.min(s);
            }
        }
        ChildMap::Mapped { all_valid: true } => {
            let mut src_off = 0usize;
            for a in 0..m_c - 1 {
                let fa = map[a] as usize;
                let row_len = m_c - 1 - a;
                let dst_off = tri_row_start(f, fa);
                let dst = &mut front[dst_off..];
                let src = &cb[src_off..src_off + row_len];
                src_off += row_len;
                for (&fb, &s) in map[a + 1..m_c].iter().zip(src) {
                    let col = fb as usize - fa - 1;
                    dst[col] = dst[col].min(s);
                }
            }
        }
        ChildMap::Mapped { all_valid: false } => {
            let mut src_off = 0usize;
            for a in 0..m_c - 1 {
                let row_len = m_c - 1 - a;
                let fa = map[a];
                let src = &cb[src_off..src_off + row_len];
                src_off += row_len;
                if fa == NONE {
                    continue;
                }
                let fa = fa as usize;
                let dst_off = tri_row_start(f, fa);
                let dst = &mut front[dst_off..];
                for (&fb, &s) in map[a + 1..m_c].iter().zip(src) {
                    if fb != NONE && (fb as usize) > fa {
                        let col = fb as usize - fa - 1;
                        dst[col] = dst[col].min(s);
                    }
                }
            }
        }
    }
}

#[inline]
fn seed_symmetric_frontal(ctx: &SymmetricCtx<'_>, first: u32, end: u32, sep: &[u32], f: usize, front: &mut [f64]) {
    let k = (end - first) as usize;
    for p in 0..k {
        let x = first + p as u32;
        let row_off = tri_row_start(f, p);
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let len = ctx.stretch_len[(de >> 1) as usize];
                if len.is_finite() {
                    let col_rel = if r < end {
                        (r - x - 1) as usize
                    } else {
                        (end - x - 1) as usize + find_in_sep(sep, r).expect("a stretch missing from the hierarchy")
                    };
                    let idx = row_off + col_rel;
                    front[idx] = front[idx].min(weight_f64(len));
                }
            }
        }
    }
}

#[inline]
fn store_symmetric_arcs(ctx: &SymmetricCtx<'_>, first: u32, split: usize, front: &[f64]) {
    let arc_lo = ctx.h.up_first[first as usize] as usize;
    for (dst, &val) in ctx.w[arc_lo..arc_lo + split].iter().zip(&front[..split]) {
        dst.store(val.to_bits(), Ordering::Relaxed);
    }
}

#[inline]
fn eval_symmetric_leaf(ctx: &SymmetricCtx<'_>, sn: u32, scratch: &mut SymmetricScratch, tick: &mut u32) -> bool {
    *tick = tick.wrapping_add(1);
    if (*tick & 255) == 0 && ctx.latch.poll() {
        return false;
    }

    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let has_parent = ctx.tree.parent(sn) != NONE;

    if k == 1 && m == 0 {
        return true;
    }

    if k == 1 && m == 1 {
        let x = first;
        let p = sep[0];
        let mut v0 = f64::INFINITY;
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let len = ctx.stretch_len[(de >> 1) as usize];
                if len.is_finite() {
                    assert_eq!(r, p, "a stretch missing from the hierarchy");
                    v0 = v0.min(weight_f64(len));
                }
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        ctx.w[arc_lo].store(v0.to_bits(), Ordering::Relaxed);
        return true;
    }

    if k == 1 && m <= 16 {
        let x = first;
        let mut own = [f64::INFINITY; 16];
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let len = ctx.stretch_len[(de >> 1) as usize];
                if len.is_finite() {
                    let pos = find_in_sep(sep, r).expect("a stretch missing from the hierarchy");
                    own[pos] = own[pos].min(weight_f64(len));
                }
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        for (dst, &val) in ctx.w[arc_lo..arc_lo + m].iter().zip(&own[..m]) {
            dst.store(val.to_bits(), Ordering::Relaxed);
        }
        if has_parent {
            let clen = tri_len(m);
            scratch.cb.reserve(clen);
            for i in 0..m - 1 {
                let wi = own[i];
                for &wj in &own[i + 1..m] {
                    scratch.cb.push(wi + wj);
                }
            }
        }
        return true;
    }

    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    scratch.front.clear();
    scratch.front.resize(tlen, f64::INFINITY);
    seed_symmetric_frontal(ctx, first, end, sep, f, &mut scratch.front);

    if !eliminate_symmetric(f, k, &mut scratch.front, ctx.heavy, ctx.latch) {
        return false;
    }
    store_symmetric_arcs(ctx, first, split, &scratch.front);

    if has_parent && split < tlen {
        scratch.cb.extend_from_slice(&scratch.front[split..tlen]);
    }
    true
}

#[inline]
fn finish_symmetric_internal(ctx: &SymmetricCtx<'_>, sn: u32, cb_mark: usize, scratch: &mut SymmetricScratch, tick: &mut u32) -> bool {
    *tick = tick.wrapping_add(1);
    if (*tick & 255) == 0 && ctx.latch.poll() {
        return false;
    }

    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    if k == 1 && m == 0 {
        scratch.cb.truncate(cb_mark);
        return true;
    }

    if k == 1 && m == 1 {
        let x = first;
        let p = sep[0];
        let mut v0 = f64::INFINITY;
        let mut cursor = cb_mark;
        for &c in children {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            let clen = tri_len(u_c.len());
            if clen > 0 {
                if u_c.len() == 2 && u_c[0] == x && u_c[1] == p {
                    v0 = v0.min(scratch.cb[cursor]);
                }
                cursor += clen;
            }
        }
        scratch.cb.truncate(cb_mark);
        let v = ctx.junction[x as usize];
        for &de in ctx.j.out_arcs(v) {
            let r = ctx.h.rank[ctx.j.head(de) as usize];
            if r > x {
                let len = ctx.stretch_len[(de >> 1) as usize];
                if len.is_finite() {
                    assert_eq!(r, p, "a stretch missing from the hierarchy");
                    v0 = v0.min(weight_f64(len));
                }
            }
        }
        let arc_lo = ctx.h.up_first[x as usize] as usize;
        ctx.w[arc_lo].store(v0.to_bits(), Ordering::Relaxed);
        return true;
    }

    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    scratch.front.clear();
    scratch.front.resize(tlen, f64::INFINITY);

    seed_symmetric_frontal(ctx, first, end, sep, f, &mut scratch.front);

    let mut cursor = cb_mark;
    for &c in children {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        let clen = tri_len(u_c.len());
        if clen > 0 {
            scatter_symmetric(
                first,
                end,
                sep,
                f,
                u_c,
                &scratch.cb[cursor..cursor + clen],
                &mut scratch.front,
                &mut scratch.map,
            );
            cursor += clen;
        }
    }
    debug_assert_eq!(cursor, scratch.cb.len());
    scratch.cb.truncate(cb_mark);

    if !eliminate_symmetric(f, k, &mut scratch.front, ctx.heavy, ctx.latch) {
        return false;
    }
    store_symmetric_arcs(ctx, first, split, &scratch.front);

    if has_parent && split < tlen {
        scratch.cb.extend_from_slice(&scratch.front[split..tlen]);
    }
    true
}

/// Evaluates `root_sn`'s entire subtree sequentially using an explicit heap DFS
/// stack (O(1) OS call stack frames at any tree depth).
fn eval_symmetric_seq(ctx: &SymmetricCtx<'_>, root_sn: u32, scratch: &mut SymmetricScratch, tick: &mut u32) -> bool {
    if ctx.tree.children(root_sn).is_empty() {
        return eval_symmetric_leaf(ctx, root_sn, scratch, tick);
    }
    scratch.frames.clear();
    scratch.frames.push(BottomUpFrame {
        sn: root_sn,
        cb_mark: scratch.cb.len(),
        next_child: 0,
    });
    while let Some(frame) = scratch.frames.last_mut() {
        let sn = frame.sn;
        let children = ctx.tree.children(sn);
        if frame.next_child < children.len() {
            let c = children[frame.next_child];
            frame.next_child += 1;
            if ctx.tree.children(c).is_empty() {
                if !eval_symmetric_leaf(ctx, c, scratch, tick) {
                    return false;
                }
            } else {
                let mark = scratch.cb.len();
                scratch.frames.push(BottomUpFrame {
                    sn: c,
                    cb_mark: mark,
                    next_child: 0,
                });
            }
        } else {
            let frame = scratch.frames.pop().unwrap();
            if !finish_symmetric_internal(ctx, frame.sn, frame.cb_mark, scratch, tick) {
                return false;
            }
        }
    }
    true
}

fn finish_symmetric_spine_node(ctx: &SymmetricCtx<'_>, sn: u32, heavy0_cb: Vec<f64>, scratch: &mut SymmetricScratch, tick: &mut u32) -> Option<Vec<f64>> {
    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    scratch.cb.clear();
    for &c in &children[1..] {
        if !eval_symmetric_seq(ctx, c, scratch, tick) {
            return None;
        }
    }

    scratch.front.clear();
    scratch.front.resize(tlen, f64::INFINITY);
    seed_symmetric_frontal(ctx, first, end, sep, f, &mut scratch.front);

    if !heavy0_cb.is_empty() {
        let u_c0 = ctx.h.up(ctx.tree.last_rank(children[0]));
        scatter_symmetric(first, end, sep, f, u_c0, &heavy0_cb, &mut scratch.front, &mut scratch.map);
    }
    drop(heavy0_cb);

    let mut cursor = 0usize;
    for &c in &children[1..] {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        let clen = tri_len(u_c.len());
        if clen > 0 {
            scatter_symmetric(
                first,
                end,
                sep,
                f,
                u_c,
                &scratch.cb[cursor..cursor + clen],
                &mut scratch.front,
                &mut scratch.map,
            );
            cursor += clen;
        }
    }
    scratch.cb.clear();

    if !eliminate_symmetric(f, k, &mut scratch.front, ctx.heavy, ctx.latch) {
        return None;
    }
    store_symmetric_arcs(ctx, first, split, &scratch.front);

    if has_parent && split < tlen {
        Some(scratch.front[split..tlen].to_vec())
    } else {
        Some(Vec::new())
    }
}

fn eval_symmetric_par_fork(ctx: &SymmetricCtx<'_>, sn: u32, n_heavy: usize, par_depth: u32) -> Option<Vec<f64>> {
    let first = ctx.tree.first_rank(sn);
    let end = ctx.tree.end_rank(sn);
    let k = (end - first) as usize;
    let sep = ctx.h.up(end - 1);
    let m = sep.len();
    let f = k + m;
    let tlen = tri_len(f);
    let split = tri_row_start(f, k);
    let children = ctx.tree.children(sn);
    let has_parent = ctx.tree.parent(sn) != NONE;

    let heavy_children = &children[..n_heavy];
    let light_children = &children[n_heavy..];
    let next_depth = par_depth + 1;

    let eval_light = || -> Option<SymmetricScratch> {
        let mut scratch = SymmetricScratch::default();
        let mut tick = 0u32;
        for &c in light_children {
            if !eval_symmetric_seq(ctx, c, &mut scratch, &mut tick) {
                return None;
            }
        }
        Some(scratch)
    };

    let (heavy_cbs, light_scratch): (Vec<Vec<f64>>, Option<SymmetricScratch>) = match (n_heavy, light_children.is_empty()) {
        (0, true) => (Vec::new(), None),
        (0, false) => (Vec::new(), Some(eval_light()?)),
        (1, true) => (vec![eval_symmetric_par(ctx, heavy_children[0], next_depth)?], None),
        (1, false) => {
            let (h0, ls) = rayon::join(|| eval_symmetric_par(ctx, heavy_children[0], next_depth), eval_light);
            (vec![h0?], Some(ls?))
        }
        (2, true) => {
            let (h0, h1) = rayon::join(
                || eval_symmetric_par(ctx, heavy_children[0], next_depth),
                || eval_symmetric_par(ctx, heavy_children[1], next_depth),
            );
            (vec![h0?, h1?], None)
        }
        (2, false) => {
            let ((h0, h1), ls) = rayon::join(
                || {
                    rayon::join(
                        || eval_symmetric_par(ctx, heavy_children[0], next_depth),
                        || eval_symmetric_par(ctx, heavy_children[1], next_depth),
                    )
                },
                eval_light,
            );
            (vec![h0?, h1?], Some(ls?))
        }
        (_, true) => {
            let cbs = heavy_children
                .par_iter()
                .map(|&c| eval_symmetric_par(ctx, c, next_depth))
                .collect::<Option<Vec<_>>>()?;
            (cbs, None)
        }
        (_, false) => {
            let (cbs, ls) = rayon::join(
                || {
                    heavy_children
                        .par_iter()
                        .map(|&c| eval_symmetric_par(ctx, c, next_depth))
                        .collect::<Option<Vec<_>>>()
                },
                eval_light,
            );
            (cbs?, Some(ls?))
        }
    };

    if ctx.latch.is_stopped() {
        return None;
    }

    let mut front = vec![f64::INFINITY; tlen];
    let mut map = Vec::new();
    seed_symmetric_frontal(ctx, first, end, sep, f, &mut front);

    for (&c, cb) in heavy_children.iter().zip(heavy_cbs) {
        let u_c = ctx.h.up(ctx.tree.last_rank(c));
        if !cb.is_empty() {
            scatter_symmetric(first, end, sep, f, u_c, &cb, &mut front, &mut map);
        }
        drop(cb);
    }
    if let Some(ls) = light_scratch {
        let mut cursor = 0usize;
        for &c in light_children {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            let clen = tri_len(u_c.len());
            if clen > 0 {
                scatter_symmetric(first, end, sep, f, u_c, &ls.cb[cursor..cursor + clen], &mut front, &mut map);
                cursor += clen;
            }
        }
    }

    if !eliminate_symmetric(f, k, &mut front, ctx.heavy, ctx.latch) {
        return None;
    }
    store_symmetric_arcs(ctx, first, split, &front);

    if has_parent && split < tlen {
        Some(front[split..tlen].to_vec())
    } else {
        Some(Vec::new())
    }
}

fn eval_symmetric_par(ctx: &SymmetricCtx<'_>, start_sn: u32, par_depth: u32) -> Option<Vec<f64>> {
    let mut spine: Vec<u32> = Vec::new();
    let mut cur = start_sn;
    let mut cur_cb = loop {
        if ctx.latch.poll() {
            return None;
        }
        if par_depth >= MAX_PAR_DEPTH || ctx.tree.subtree_tris(cur) < ctx.par_subtree_tris {
            let mut scratch = SymmetricScratch::default();
            let mut tick = 0u32;
            if !eval_symmetric_seq(ctx, cur, &mut scratch, &mut tick) {
                return None;
            }
            break scratch.cb;
        }
        let children = ctx.tree.children(cur);
        let n_heavy = children.partition_point(|&c| ctx.tree.subtree_tris(c) >= ctx.par_subtree_tris);
        if n_heavy == 1 {
            let light_tris: u64 = children[1..].iter().map(|&c| ctx.tree.subtree_tris(c)).sum();
            if children.len() == 1 || light_tris < ctx.par_subtree_tris {
                spine.push(cur);
                cur = children[0];
                continue;
            }
        }
        break eval_symmetric_par_fork(ctx, cur, n_heavy, par_depth)?;
    };

    if !spine.is_empty() {
        let mut scratch = SymmetricScratch::default();
        let mut tick = 0u32;
        while let Some(sn) = spine.pop() {
            tick = tick.wrapping_add(1);
            if (tick & 255) == 0 && ctx.latch.poll() {
                return None;
            }
            cur_cb = finish_symmetric_spine_node(ctx, sn, cur_cb, &mut scratch, &mut tick)?;
        }
    }
    Some(cur_cb)
}

/// Multifrontal bottom-up symmetric basic customization (`f64` per arc, `SWDIST01`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn basic_symmetric(
    h: &Hierarchy,
    j: &Junctions<'_>,
    stretch_len: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<AtomicU64>> {
    basic_symmetric_inner(h, j, stretch_len, junction, tree, heavy, PAR_SUBTREE_TRIS, stop)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn basic_symmetric_with_par(
    h: &Hierarchy,
    j: &Junctions<'_>,
    stretch_len: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<AtomicU64>> {
    basic_symmetric_inner(h, j, stretch_len, junction, tree, heavy, par_subtree_tris, stop)
}

#[allow(clippy::too_many_arguments)]
fn basic_symmetric_inner(
    h: &Hierarchy,
    j: &Junctions<'_>,
    stretch_len: &[f32],
    junction: &[u32],
    tree: &SupernodeTree,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<AtomicU64>> {
    let n = h.n_states();
    assert_eq!(n, j.n_junctions(), "a hierarchy of {n} for {} junctions", j.n_junctions());
    assert_eq!(stretch_len.len(), j.n_stretches());
    assert_eq!(junction.len(), n, "topology prep size mismatch");
    assert_eq!(tree.n_ranks(), n, "topology prep supernode mismatch");

    let latch = StopLatch::new(stop);
    if latch.poll() {
        return None;
    }

    let n_arcs = h.n_arcs();
    assert_eq!(h.up_first[n] as usize, n_arcs, "hierarchy up_first bounds mismatch");
    let inf = f64::INFINITY.to_bits();
    let w: Vec<AtomicU64> = (0..n_arcs).into_par_iter().map(|_| AtomicU64::new(inf)).collect();
    if tree.is_empty() {
        return Some(w);
    }

    let ctx = SymmetricCtx {
        h,
        j,
        stretch_len,
        junction,
        tree,
        w: &w,
        heavy,
        par_subtree_tris,
        latch: &latch,
    };

    let roots = tree.roots();
    let n_heavy = roots.partition_point(|&r| tree.subtree_tris(r) >= par_subtree_tris);
    let heavy_roots = &roots[..n_heavy];
    let light_roots = &roots[n_heavy..];

    let run_heavy = || -> bool {
        if heavy_roots.len() == 1 {
            eval_symmetric_par(&ctx, heavy_roots[0], 0).is_some()
        } else {
            heavy_roots.par_iter().all(|&r| eval_symmetric_par(&ctx, r, 0).is_some())
        }
    };
    let run_light = || -> bool {
        if light_roots.is_empty() {
            return true;
        }
        light_roots.par_chunks(256).all(|chunk| {
            let mut scratch = SymmetricScratch::default();
            let mut tick = 0u32;
            for &r in chunk {
                scratch.cb.clear();
                if !eval_symmetric_seq(&ctx, r, &mut scratch, &mut tick) {
                    return false;
                }
            }
            true
        })
    };

    let (ok_h, ok_l) = match (heavy_roots.is_empty(), light_roots.is_empty()) {
        (true, true) => (true, true),
        (false, true) => (run_heavy(), true),
        (true, false) => (true, run_light()),
        (false, false) => rayon::join(run_heavy, run_light),
    };
    if !(ok_h && ok_l) || latch.is_stopped() {
        return None;
    }
    Some(w)
}

// ============================================================================
// Directed Top-Down Perfect / Pruned Multifrontal Customization
// ============================================================================

struct PerfectCtx<'a> {
    h: &'a Hierarchy,
    tree: &'a SupernodeTree,
    w: &'a [[AtomicU64; 2]],
    prune: bool,
    heavy: usize,
    par_subtree_tris: u64,
    latch: &'a StopLatch<'a>,
}

#[derive(Default)]
struct PerfectScratch {
    /// Stack of gathered parent separator blocks passed top-down to children.
    sep_up: Vec<f64>,
    sep_dn: Vec<f64>,
    /// Reusable frontal perfect matrix for the current supernode.
    front_up: Vec<f64>,
    front_dn: Vec<f64>,
    /// Reusable per-pivot `best` vectors during descending relaxation.
    best_up: Vec<f64>,
    best_dn: Vec<f64>,
    /// Reusable child-to-parent index map.
    map: Vec<u32>,
    /// Explicit LIFO supernode stack matching `sep_up`/`sep_dn` 1-to-1.
    todo: Vec<u32>,
}

/// Gathers a child's `m_c × m_c` packed upper-triangular perfect separator
/// block out of its parent's finalized dense perfect frontal matrix `(m_up, m_dn)`.
#[allow(clippy::too_many_arguments)]
fn gather_perfect_sep(
    first: u32,
    end: u32,
    sep: &[u32],
    f: usize,
    u_c: &[u32],
    m_up: &[f64],
    m_dn: &[f64],
    out_up: &mut Vec<f64>,
    out_dn: &mut Vec<f64>,
    map: &mut Vec<u32>,
) {
    let m_c = u_c.len();
    if m_c < 2 {
        return;
    }
    let clen = tri_len(m_c);
    if m_c == 2 {
        if let (Some(fa), Some(fb)) = (find_in_frontal(first, end, sep, u_c[0]), find_in_frontal(first, end, sep, u_c[1]))
            && fa < fb
        {
            let idx = tri_row_start(f, fa) + (fb - fa - 1);
            out_up.push(m_up[idx]);
            out_dn.push(m_dn[idx]);
        } else {
            out_up.push(f64::INFINITY);
            out_dn.push(f64::INFINITY);
        }
        return;
    }
    match map_child_to_parent(first, end, sep, f, u_c, map) {
        ChildMap::ExactSuffix(base) => {
            let src_off = tri_row_start(f, base);
            out_up.extend_from_slice(&m_up[src_off..src_off + clen]);
            out_dn.extend_from_slice(&m_dn[src_off..src_off + clen]);
        }
        ChildMap::Mapped { all_valid: true } => {
            out_up.reserve(clen);
            out_dn.reserve(clen);
            for a in 0..m_c - 1 {
                let fa = map[a] as usize;
                let src_off = tri_row_start(f, fa);
                let src_u = &m_up[src_off..];
                let src_d = &m_dn[src_off..];
                for &fb in &map[a + 1..m_c] {
                    let col = fb as usize - fa - 1;
                    out_up.push(src_u[col]);
                    out_dn.push(src_d[col]);
                }
            }
        }
        ChildMap::Mapped { all_valid: false } => {
            out_up.reserve(clen);
            out_dn.reserve(clen);
            for a in 0..m_c - 1 {
                let fa = map[a];
                if fa == NONE {
                    for _ in a + 1..m_c {
                        out_up.push(f64::INFINITY);
                        out_dn.push(f64::INFINITY);
                    }
                    continue;
                }
                let fa = fa as usize;
                let src_off = tri_row_start(f, fa);
                let src_u = &m_up[src_off..];
                let src_d = &m_dn[src_off..];
                for &fb in &map[a + 1..m_c] {
                    if fb != NONE && (fb as usize) > fa {
                        let col = fb as usize - fa - 1;
                        out_up.push(src_u[col]);
                        out_dn.push(src_d[col]);
                    } else {
                        out_up.push(f64::INFINITY);
                        out_dn.push(f64::INFINITY);
                    }
                }
            }
        }
    }
}

/// Relaxes one row `p` of `sn` (`own_u`, `own_d` of length `d`) against all
/// upper triangles `(p, u, v)` using already-perfect trailing rows `rest_u`/`rest_d`.
#[allow(clippy::too_many_arguments)]
fn relax_perfect_row(d: usize, own_u: &[f64], own_d: &[f64], rest_u: &[f64], rest_d: &[f64], best_u: &mut Vec<f64>, best_d: &mut Vec<f64>, heavy: usize) {
    best_u.clear();
    best_u.extend_from_slice(own_u);
    best_d.clear();
    best_d.extend_from_slice(own_d);
    if d < 2 {
        return;
    }

    if tri_len(d) < heavy || d < 32 {
        let mut cur_u = rest_u;
        let mut cur_d = rest_d;
        for i_rel in 0..d - 1 {
            let row_len = d - 1 - i_rel;
            let (uv_row, next_u) = cur_u.split_at(row_len);
            let (vu_row, next_d) = cur_d.split_at(row_len);
            cur_u = next_u;
            cur_d = next_d;

            let x_to_u = own_u[i_rel];
            let u_to_x = own_d[i_rel];
            let mut acc_u = best_u[i_rel];
            let mut acc_d = best_d[i_rel];
            if x_to_u != f64::INFINITY && u_to_x != f64::INFINITY {
                for (((((bu, bd), &uv), &vu), &xv), &vx) in best_u[i_rel + 1..]
                    .iter_mut()
                    .zip(&mut best_d[i_rel + 1..])
                    .zip(uv_row)
                    .zip(vu_row)
                    .zip(&own_u[i_rel + 1..])
                    .zip(&own_d[i_rel + 1..])
                {
                    *bu = bu.min(x_to_u + uv);
                    *bd = bd.min(vu + u_to_x);
                    acc_u = acc_u.min(xv + vu);
                    acc_d = acc_d.min(uv + vx);
                }
            } else {
                if x_to_u != f64::INFINITY {
                    for (b, &uv) in best_u[i_rel + 1..].iter_mut().zip(uv_row) {
                        *b = b.min(x_to_u + uv);
                    }
                }
                if u_to_x != f64::INFINITY {
                    for (b, &vu) in best_d[i_rel + 1..].iter_mut().zip(vu_row) {
                        *b = b.min(vu + u_to_x);
                    }
                }
                for ((&xv, &vu), (&uv, &vx)) in own_u[i_rel + 1..].iter().zip(vu_row).zip(uv_row.iter().zip(&own_d[i_rel + 1..])) {
                    acc_u = acc_u.min(xv + vu);
                    acc_d = acc_d.min(uv + vx);
                }
            }
            best_u[i_rel] = acc_u;
            best_d[i_rel] = acc_d;
        }
    } else {
        let (least_u, least_d) = (0..d - 1)
            .into_par_iter()
            .with_min_len(16)
            .fold(
                || (vec![f64::INFINITY; d], vec![f64::INFINITY; d]),
                |(mut acc_u, mut acc_d), i_rel| {
                    let row_off = tri_row_start(d, i_rel);
                    let row_len = d - 1 - i_rel;
                    let uv_row = &rest_u[row_off..row_off + row_len];
                    let vu_row = &rest_d[row_off..row_off + row_len];
                    let x_to_u = own_u[i_rel];
                    let u_to_x = own_d[i_rel];
                    if x_to_u != f64::INFINITY {
                        for (b, &uv) in acc_u[i_rel + 1..].iter_mut().zip(uv_row) {
                            *b = b.min(x_to_u + uv);
                        }
                    }
                    if u_to_x != f64::INFINITY {
                        for (b, &vu) in acc_d[i_rel + 1..].iter_mut().zip(vu_row) {
                            *b = b.min(vu + u_to_x);
                        }
                    }
                    let mut au = acc_u[i_rel];
                    let mut ad = acc_d[i_rel];
                    for ((&xv, &vu), (&uv, &vx)) in own_u[i_rel + 1..].iter().zip(vu_row).zip(uv_row.iter().zip(&own_d[i_rel + 1..])) {
                        au = au.min(xv + vu);
                        ad = ad.min(uv + vx);
                    }
                    acc_u[i_rel] = au;
                    acc_d[i_rel] = ad;
                    (acc_u, acc_d)
                },
            )
            .reduce(
                || (vec![f64::INFINITY; d], vec![f64::INFINITY; d]),
                |(mut au, mut ad), (bu, bd)| {
                    for (a, &b) in au.iter_mut().zip(&bu) {
                        *a = a.min(b);
                    }
                    for (a, &b) in ad.iter_mut().zip(&bd) {
                        *a = a.min(b);
                    }
                    (au, ad)
                },
            );
        for (a, &b) in best_u.iter_mut().zip(&least_u) {
            *a = a.min(b);
        }
        for (a, &b) in best_d.iter_mut().zip(&least_d) {
            *a = a.min(b);
        }
    }
}

/// Runs top-down perfect relaxation on supernode `sn` inside `(front_up, front_dn)`,
/// updating `ctx.w` and overwriting `front[0..split]` with finalized perfect weights.
/// Returns `Some(changed_finite_count)` or `None` if cancelled.
#[allow(clippy::too_many_arguments)]
fn compute_perfect_frontal(
    ctx: &PerfectCtx<'_>,
    first: u32,
    k: usize,
    f: usize,
    front_up: &mut [f64],
    front_dn: &mut [f64],
    best_u: &mut Vec<f64>,
    best_d: &mut Vec<f64>,
) -> Option<u64> {
    let arc_lo = ctx.h.up_first[first as usize] as usize;
    let mut changed = 0u64;
    for p in (0..k).rev() {
        let d = f - 1 - p;
        if d < 2 {
            continue;
        }
        if f >= 64 && ctx.latch.poll() {
            return None;
        }
        let p_off = tri_row_start(f, p);
        let split = p_off + d;
        {
            let (left_u, rest_u) = front_up.split_at(split);
            let (left_d, rest_d) = front_dn.split_at(split);
            let own_u = &left_u[p_off..split];
            let own_d = &left_d[p_off..split];
            relax_perfect_row(d, own_u, own_d, rest_u, rest_d, best_u, best_d, ctx.heavy);
        }
        let own_u = &mut front_up[p_off..split];
        let own_d = &mut front_dn[p_off..split];
        let w_row = &ctx.w[arc_lo + p_off..arc_lo + split];
        for idx in 0..d {
            let was_u = own_u[idx];
            let now_u = best_u[idx];
            if now_u < was_u {
                changed += u64::from(was_u.is_finite());
                let out_u = if ctx.prune { f64::INFINITY } else { now_u };
                w_row[idx][0].store(out_u.to_bits(), Ordering::Relaxed);
                own_u[idx] = now_u;
            }
            let was_d = own_d[idx];
            let now_d = best_d[idx];
            if now_d < was_d {
                changed += u64::from(was_d.is_finite());
                let out_d = if ctx.prune { f64::INFINITY } else { now_d };
                w_row[idx][1].store(out_d.to_bits(), Ordering::Relaxed);
                own_d[idx] = now_d;
            }
        }
    }
    Some(changed)
}

/// Evaluates `root_sn` and its entire subtree top-down iteratively (O(1) OS call
/// stack frames at any tree depth). On entry, the top `tri_len(m)` entries of
/// `scratch.sep_up`/`scratch.sep_dn` hold `root_sn`'s parent-supplied perfect
/// separator matrix `P_{U_root}`, which this function consumes before returning.
fn eval_perfect_seq(ctx: &PerfectCtx<'_>, root_sn: u32, scratch: &mut PerfectScratch, tick: &mut u32) -> Option<u64> {
    scratch.todo.clear();
    scratch.todo.push(root_sn);
    let mut total_changed = 0u64;

    while let Some(sn) = scratch.todo.pop() {
        *tick = tick.wrapping_add(1);
        if (*tick & 255) == 0 && ctx.latch.poll() {
            return None;
        }

        let first = ctx.tree.first_rank(sn);
        let end = ctx.tree.end_rank(sn);
        let k = (end - first) as usize;
        let sep = ctx.h.up(end - 1);
        let m = sep.len();
        let f = k + m;
        let split = tri_row_start(f, k);
        let sep_len = tri_len(m);
        let tlen = split + sep_len;
        let children = ctx.tree.children(sn);
        let sep_base = scratch.sep_up.len() - sep_len;

        // Fast path: leaf single vertex needs no frontal copy — relax directly against `sep_up`/`sep_dn`.
        if k == 1 && children.is_empty() {
            if m < 2 {
                scratch.sep_up.truncate(sep_base);
                scratch.sep_dn.truncate(sep_base);
                continue;
            }
            let arc_lo = ctx.h.up_first[first as usize] as usize;
            let w_row = &ctx.w[arc_lo..arc_lo + m];
            scratch.front_up.clear();
            scratch.front_dn.clear();
            for pair in w_row {
                scratch.front_up.push(f64::from_bits(pair[0].load(Ordering::Relaxed)));
                scratch.front_dn.push(f64::from_bits(pair[1].load(Ordering::Relaxed)));
            }
            relax_perfect_row(
                m,
                &scratch.front_up,
                &scratch.front_dn,
                &scratch.sep_up[sep_base..],
                &scratch.sep_dn[sep_base..],
                &mut scratch.best_up,
                &mut scratch.best_dn,
                ctx.heavy,
            );
            scratch.sep_up.truncate(sep_base);
            scratch.sep_dn.truncate(sep_base);
            for idx in 0..m {
                let was_u = scratch.front_up[idx];
                let now_u = scratch.best_up[idx];
                if now_u < was_u {
                    total_changed += u64::from(was_u.is_finite());
                    let out_u = if ctx.prune { f64::INFINITY } else { now_u };
                    w_row[idx][0].store(out_u.to_bits(), Ordering::Relaxed);
                }
                let was_d = scratch.front_dn[idx];
                let now_d = scratch.best_dn[idx];
                if now_d < was_d {
                    total_changed += u64::from(was_d.is_finite());
                    let out_d = if ctx.prune { f64::INFINITY } else { now_d };
                    w_row[idx][1].store(out_d.to_bits(), Ordering::Relaxed);
                }
            }
            continue;
        }

        // Load `sn`'s basic arcs [0..split] and pop its perfect separator [split..tlen].
        scratch.front_up.clear();
        scratch.front_up.reserve(tlen);
        scratch.front_dn.clear();
        scratch.front_dn.reserve(tlen);
        let arc_lo = ctx.h.up_first[first as usize] as usize;
        for pair in &ctx.w[arc_lo..arc_lo + split] {
            scratch.front_up.push(f64::from_bits(pair[0].load(Ordering::Relaxed)));
            scratch.front_dn.push(f64::from_bits(pair[1].load(Ordering::Relaxed)));
        }
        scratch.front_up.extend_from_slice(&scratch.sep_up[sep_base..]);
        scratch.front_dn.extend_from_slice(&scratch.sep_dn[sep_base..]);
        scratch.sep_up.truncate(sep_base);
        scratch.sep_dn.truncate(sep_base);

        total_changed += compute_perfect_frontal(
            ctx,
            first,
            k,
            f,
            &mut scratch.front_up,
            &mut scratch.front_dn,
            &mut scratch.best_up,
            &mut scratch.best_dn,
        )?;

        // Push children and their gathered separator blocks in REVERSE order so
        // the heaviest child (`children[0]`) sits on top of both LIFO stacks
        // and is popped/freed first.
        for &c in children.iter().rev() {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            gather_perfect_sep(
                first,
                end,
                sep,
                f,
                u_c,
                &scratch.front_up,
                &scratch.front_dn,
                &mut scratch.sep_up,
                &mut scratch.sep_dn,
                &mut scratch.map,
            );
            scratch.todo.push(c);
        }
    }

    Some(total_changed)
}

/// Evaluates `start_sn` and its subtree top-down in parallel across heavy
/// branches, tail-looping down single-heavy-child spines and bounding parallel
/// fork depth at `MAX_PAR_DEPTH`.
fn eval_perfect_par(ctx: &PerfectCtx<'_>, start_sn: u32, parent_sep: DirectedCb, par_depth: u32) -> Option<u64> {
    let mut cur = start_sn;
    let mut cur_sep = parent_sep;
    let mut acc_changed = 0u64;
    let mut spine_tick = 0u32;

    loop {
        spine_tick = spine_tick.wrapping_add(1);
        if (spine_tick == 1 || (spine_tick & 255) == 0) && ctx.latch.poll() {
            return None;
        }
        if par_depth >= MAX_PAR_DEPTH || ctx.tree.subtree_tris(cur) < ctx.par_subtree_tris {
            let mut scratch = PerfectScratch {
                sep_up: cur_sep.up,
                sep_dn: cur_sep.dn,
                ..PerfectScratch::default()
            };
            let mut tick = 0u32;
            return Some(acc_changed + eval_perfect_seq(ctx, cur, &mut scratch, &mut tick)?);
        }

        let first = ctx.tree.first_rank(cur);
        let end = ctx.tree.end_rank(cur);
        let k = (end - first) as usize;
        let sep = ctx.h.up(end - 1);
        let m = sep.len();
        let f = k + m;
        let split = tri_row_start(f, k);
        let sep_len = tri_len(m);
        let tlen = split + sep_len;
        debug_assert_eq!(cur_sep.up.len(), sep_len);

        let mut front_up = Vec::with_capacity(tlen);
        let mut front_dn = Vec::with_capacity(tlen);
        let arc_lo = ctx.h.up_first[first as usize] as usize;
        for pair in &ctx.w[arc_lo..arc_lo + split] {
            front_up.push(f64::from_bits(pair[0].load(Ordering::Relaxed)));
            front_dn.push(f64::from_bits(pair[1].load(Ordering::Relaxed)));
        }
        front_up.extend_from_slice(&cur_sep.up);
        front_dn.extend_from_slice(&cur_sep.dn);
        drop(cur_sep);

        let mut best_u = Vec::new();
        let mut best_d = Vec::new();
        acc_changed += compute_perfect_frontal(ctx, first, k, f, &mut front_up, &mut front_dn, &mut best_u, &mut best_d)?;
        drop((best_u, best_d));

        let children = ctx.tree.children(cur);
        if children.is_empty() {
            return Some(acc_changed);
        }

        let n_heavy = children.partition_point(|&c| ctx.tree.subtree_tris(c) >= ctx.par_subtree_tris);
        let heavy_children = &children[..n_heavy];
        let light_children = &children[n_heavy..];

        let mut map = Vec::new();
        let mut heavy_seps = Vec::with_capacity(n_heavy);
        for &c in heavy_children {
            let u_c = ctx.h.up(ctx.tree.last_rank(c));
            let mut su = Vec::new();
            let mut sd = Vec::new();
            gather_perfect_sep(first, end, sep, f, u_c, &front_up, &front_dn, &mut su, &mut sd, &mut map);
            heavy_seps.push(DirectedCb { up: su, dn: sd });
        }

        let light_scratch = if !light_children.is_empty() {
            let mut ls = PerfectScratch::default();
            for &c in light_children.iter().rev() {
                let u_c = ctx.h.up(ctx.tree.last_rank(c));
                gather_perfect_sep(first, end, sep, f, u_c, &front_up, &front_dn, &mut ls.sep_up, &mut ls.sep_dn, &mut map);
            }
            Some(ls)
        } else {
            None
        };

        // Free `cur`'s frontal matrix BEFORE recursing into children so peak RAM stays O(1) along deep chains.
        drop((front_up, front_dn, map));

        let run_light = move |mut ls: PerfectScratch| -> Option<u64> {
            let mut sum = 0u64;
            let mut tick = 0u32;
            for &c in light_children {
                sum += eval_perfect_seq(ctx, c, &mut ls, &mut tick)?;
            }
            Some(sum)
        };

        // Tail-loop down single-heavy-child spines with no or small light siblings (zero stack growth).
        if n_heavy == 1 {
            let light_tris: u64 = light_children.iter().map(|&c| ctx.tree.subtree_tris(c)).sum();
            if light_scratch.is_none() || light_tris < ctx.par_subtree_tris {
                if let Some(ls) = light_scratch {
                    acc_changed += run_light(ls)?;
                }
                cur = heavy_children[0];
                cur_sep = heavy_seps.pop().unwrap();
                continue;
            }
        }

        let next_depth = par_depth + 1;
        let child_changed = match (n_heavy, light_scratch) {
            (0, None) => 0,
            (0, Some(ls)) => run_light(ls)?,
            (1, None) => {
                let s0 = heavy_seps.pop().unwrap();
                eval_perfect_par(ctx, heavy_children[0], s0, next_depth)?
            }
            (1, Some(ls)) => {
                let s0 = heavy_seps.pop().unwrap();
                let (a, b) = rayon::join(|| eval_perfect_par(ctx, heavy_children[0], s0, next_depth), || run_light(ls));
                a? + b?
            }
            (2, None) => {
                let s1 = heavy_seps.pop().unwrap();
                let s0 = heavy_seps.pop().unwrap();
                let (a, b) = rayon::join(
                    || eval_perfect_par(ctx, heavy_children[0], s0, next_depth),
                    || eval_perfect_par(ctx, heavy_children[1], s1, next_depth),
                );
                a? + b?
            }
            (2, Some(ls)) => {
                let s1 = heavy_seps.pop().unwrap();
                let s0 = heavy_seps.pop().unwrap();
                let ((a, b), c) = rayon::join(
                    || {
                        rayon::join(
                            || eval_perfect_par(ctx, heavy_children[0], s0, next_depth),
                            || eval_perfect_par(ctx, heavy_children[1], s1, next_depth),
                        )
                    },
                    || run_light(ls),
                );
                a? + b? + c?
            }
            (_, None) => heavy_children
                .par_iter()
                .zip(heavy_seps.into_par_iter())
                .map(|(&c, s)| eval_perfect_par(ctx, c, s, next_depth))
                .try_reduce(|| 0u64, |a, b| Some(a + b))?,
            (_, Some(ls)) => {
                let (a, b) = rayon::join(
                    || {
                        heavy_children
                            .par_iter()
                            .zip(heavy_seps.into_par_iter())
                            .map(|(&c, s)| eval_perfect_par(ctx, c, s, next_depth))
                            .try_reduce(|| 0u64, |a, b| Some(a + b))
                    },
                    || run_light(ls),
                );
                a? + b?
            }
        };

        return Some(acc_changed + child_changed);
    }
}

/// Multifrontal top-down perfect / pruned customization pass.
///
/// Updates `w` in place: when `prune == true`, strictly beaten directions are
/// replaced with `f64::INFINITY` (leaving un-beaten directions unchanged at
/// their `basic` weights); when `prune == false`, every direction is updated to
/// its exact perfect weight. Returns the count of finite directions strictly
/// beaten through higher junctions, or `None` if cancelled.
pub(crate) fn perfect_directed(
    h: &Hierarchy,
    tree: &SupernodeTree,
    w: &[[AtomicU64; 2]],
    prune: bool,
    heavy: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<u64> {
    perfect_directed_inner(h, tree, w, prune, heavy, PAR_SUBTREE_TRIS, stop)
}

#[cfg(test)]
pub(crate) fn perfect_directed_with_par(
    h: &Hierarchy,
    tree: &SupernodeTree,
    w: &[[AtomicU64; 2]],
    prune: bool,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<u64> {
    perfect_directed_inner(h, tree, w, prune, heavy, par_subtree_tris, stop)
}

fn perfect_directed_inner(
    h: &Hierarchy,
    tree: &SupernodeTree,
    w: &[[AtomicU64; 2]],
    prune: bool,
    heavy: usize,
    par_subtree_tris: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<u64> {
    assert_eq!(tree.n_ranks(), h.n_states(), "topology prep supernode mismatch");
    assert_eq!(w.len(), h.n_arcs(), "weights length mismatch");

    let latch = StopLatch::new(stop);
    if latch.poll() {
        return None;
    }
    if tree.is_empty() {
        return Some(0);
    }

    let ctx = PerfectCtx {
        h,
        tree,
        w,
        prune,
        heavy,
        par_subtree_tris,
        latch: &latch,
    };

    let roots = tree.roots();
    let n_heavy = roots.partition_point(|&r| tree.subtree_tris(r) >= par_subtree_tris);
    let heavy_roots = &roots[..n_heavy];
    let light_roots = &roots[n_heavy..];

    let run_heavy = || -> Option<u64> {
        if heavy_roots.len() == 1 {
            let r = heavy_roots[0];
            let sep_len = tri_len(tree.separator(h, r).len());
            eval_perfect_par(
                &ctx,
                r,
                DirectedCb {
                    up: vec![f64::INFINITY; sep_len],
                    dn: vec![f64::INFINITY; sep_len],
                },
                0,
            )
        } else {
            heavy_roots
                .par_iter()
                .map(|&r| {
                    let sep_len = tri_len(tree.separator(h, r).len());
                    eval_perfect_par(
                        &ctx,
                        r,
                        DirectedCb {
                            up: vec![f64::INFINITY; sep_len],
                            dn: vec![f64::INFINITY; sep_len],
                        },
                        0,
                    )
                })
                .try_reduce(|| 0u64, |a, b| Some(a + b))
        }
    };
    let run_light = || -> Option<u64> {
        if light_roots.is_empty() {
            return Some(0);
        }
        light_roots
            .par_chunks(256)
            .map(|chunk| {
                let mut scratch = PerfectScratch::default();
                let mut tick = 0u32;
                let mut sum = 0u64;
                for &r in chunk {
                    let sep_len = tri_len(tree.separator(h, r).len());
                    scratch.sep_up.clear();
                    scratch.sep_dn.clear();
                    scratch.sep_up.resize(sep_len, f64::INFINITY);
                    scratch.sep_dn.resize(sep_len, f64::INFINITY);
                    sum += eval_perfect_seq(&ctx, r, &mut scratch, &mut tick)?;
                }
                Some(sum)
            })
            .try_reduce(|| 0u64, |a, b| Some(a + b))
    };

    let total = match (heavy_roots.is_empty(), light_roots.is_empty()) {
        (true, true) => 0,
        (false, true) => run_heavy()?,
        (true, false) => run_light()?,
        (false, false) => {
            let (a, b) = rayon::join(run_heavy, run_light);
            a? + b?
        }
    };
    if latch.is_stopped() {
        return None;
    }
    Some(total)
}
