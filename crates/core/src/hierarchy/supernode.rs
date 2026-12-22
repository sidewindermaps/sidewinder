//! Supernodal elimination-tree decomposition for CCH hierarchies.
//!
//! Groups maximal contiguous rank runs `s_0, s_1, ..., s_{k-1}` (`s_i = first + i`)
//! that share the exact same upper neighborhood outside the run:
//! - `h.parent[x] == x + 1`
//! - `h.up(x)[0] == x + 1` and `h.up(x)[1..] == h.up(x + 1)`
//!
//! Intermediate ranks `s_i` (`i > 0`) are permitted to have additional
//! elimination-tree children besides `s_{i-1}` (relaxed supernodes). Every side
//! child `c` of `s_i` has its entire subtree strictly below `s_0`, and in any
//! chordal hierarchy its upper separator is a subset of `{s_i..s_{k-1}} ∪ U`,
//! where `U = h.up(s_{k-1})`. All child contribution blocks therefore scatter
//! cleanly into `S`'s dense frontal matrix `F_S = [s_0..s_{k-1}] ++ U`, and
//! eliminating `s_0..s_{k-1}` in ascending order produces bit-identical results
//! to node-by-node elimination while forming much longer runs along nested-
//! dissection separators.
//!
//! Designed to be cached inside [`super::customize::TopologyPrep`] and shared
//! across scalar weight customization, symmetric distance customization, and
//! multifrontal Turn-Table CCH customization.

use super::Hierarchy;
use crate::graph::NONE;
use std::ops::Range;

/// Exact binomial coefficient `C(n, 3) = n * (n - 1) * (n - 2) / 6`.
#[inline]
pub(crate) fn choose3(n: u64) -> u64 {
    if n < 3 {
        0
    } else {
        let n = u128::from(n);
        (n * (n - 1) * (n - 2) / 6) as u64
    }
}

/// Number of entries in the strict upper triangle of an `n × n` matrix.
#[inline(always)]
pub(crate) fn tri_len(n: usize) -> usize {
    n.saturating_mul(n.saturating_sub(1)) / 2
}

/// Start offset of row `r` (`0 <= r <= n`) in a packed row-major strict upper-
/// triangular matrix of order `n`. Row `r` (`r < n`) holds `n - 1 - r` entries
/// for columns `r + 1 .. n`.
#[inline(always)]
pub(crate) fn tri_row_start(n: usize, r: usize) -> usize {
    debug_assert!(r <= n);
    r * (2 * n - 1 - r) / 2
}

/// Supernodal decomposition of a CCH elimination tree.
///
/// Supernode IDs `0..n_supernodes()` are strictly ordered by `first_rank`,
/// which is simultaneously a valid bottom-up topological order (`parent_sn[s] > s`
/// for every non-root `s`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupernodeTree {
    /// Contiguous partition of ranks `0..n`: supernode `s` owns ranks
    /// `rank_first[s]..rank_first[s + 1]`. Length `n_supernodes + 1`, with
    /// `rank_first[0] == 0` and `rank_first[n_supernodes] == n`.
    pub rank_first: Vec<u32>,
    /// Parent supernode ID (`NONE` for root supernodes).
    pub parent_sn: Vec<u32>,
    /// Children CSR offsets (length `n_supernodes + 1`).
    pub child_first: Vec<u32>,
    /// Child supernode IDs, each supernode's slice ordered by descending
    /// `subtree_tris` (ties broken by ascending supernode ID).
    pub children: Vec<u32>,
    /// Root supernode IDs (`parent_sn[r] == NONE`), ordered by descending
    /// `subtree_tris` (ties broken by ascending supernode ID).
    pub roots: Vec<u32>,
    /// Lower triangles (`z < x < y`) eliminated in each supernode's entire
    /// subtree (including itself), saturating at `u32::MAX` (4.29B) to keep
    /// continental-scale metadata compact.
    pub subtree_tris: Vec<u32>,
    /// Exact total lower triangles across the entire hierarchy.
    pub total_tris: u64,
}

/// Summary statistics for a [`SupernodeTree`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupernodeStats {
    pub n_ranks: usize,
    pub n_supernodes: usize,
    pub n_roots: usize,
    pub max_width: usize,
    pub max_separator: usize,
    pub max_frontal: usize,
    pub total_tris: u64,
    pub tris_width_ge_2: u64,
    pub tris_width_ge_8: u64,
    pub bytes: usize,
}

impl SupernodeTree {
    /// Builds the supernodal elimination-tree decomposition of `h` in `O(N + M)`.
    pub fn new(h: &Hierarchy) -> Self {
        let n = h.n_states();
        if n == 0 {
            return Self {
                rank_first: vec![0],
                parent_sn: Vec::new(),
                child_first: vec![0],
                children: Vec::new(),
                roots: Vec::new(),
                subtree_tris: Vec::new(),
                total_tris: 0,
            };
        }

        // 1. Partition 0..n into maximal consecutive supernode runs.
        // On road graphs ~90%+ of supernodes are small, so reserving `n + 1`
        // avoids a large reallocation copy; we shrink only if significantly smaller.
        let mut rank_first = Vec::with_capacity(n + 1);
        let mut sn_of_rank = vec![0u32; n];
        rank_first.push(0u32);
        let mut cur_sn = 0u32;
        let up_first = h.up_first.as_slice();
        let up_head = h.up_head.as_slice();
        let parent = h.parent.as_slice();
        let mut prev_lo = up_first[0] as usize;
        let mut prev_hi = up_first[1] as usize;
        for x in 0..n - 1 {
            let next = (x + 1) as u32;
            let next_lo = prev_hi;
            let next_hi = up_first[x + 2] as usize;
            let prev_len = prev_hi - prev_lo;
            let next_len = next_hi - next_lo;
            let merge = parent[x] == next && prev_len == next_len + 1 && up_head[prev_lo] == next && up_head[prev_lo + 1..prev_hi] == up_head[next_lo..next_hi];
            if !merge {
                cur_sn += 1;
                rank_first.push(next);
            }
            sn_of_rank[x + 1] = cur_sn;
            prev_lo = next_lo;
            prev_hi = next_hi;
        }
        rank_first.push(n as u32);
        if rank_first.len() * 4 < rank_first.capacity() * 3 {
            rank_first.shrink_to_fit();
        }

        let n_sn = rank_first.len() - 1;

        // 2. Link parent supernodes, count children, and accumulate subtree_tris
        //    in a single bottom-up pass (0..n_sn is already topological).
        let mut parent_sn = vec![NONE; n_sn];
        let mut child_first = vec![0u32; n_sn + 1];
        let mut subtree_tris = vec![0u32; n_sn];
        let mut roots = Vec::new();
        let mut total_tris = 0u64;
        for s in 0..n_sn {
            let first = rank_first[s];
            let end = rank_first[s + 1];
            let last = end - 1;
            let k = u64::from(end - first);
            let m = (up_first[last as usize + 1] - up_first[last as usize]) as u64;
            let own_tris = choose3(k + m) - choose3(m);
            total_tris += own_tris;
            let own_sat = own_tris.min(u64::from(u32::MAX)) as u32;
            let sub = subtree_tris[s].saturating_add(own_sat);
            subtree_tris[s] = sub;

            let p = parent[last as usize];
            if p != NONE && (p as usize) > (last as usize) && (p as usize) < n {
                let psn = sn_of_rank[p as usize];
                debug_assert!(psn as usize > s, "supernode parent must have strictly higher id");
                parent_sn[s] = psn;
                child_first[psn as usize + 1] += 1;
                subtree_tris[psn as usize] = subtree_tris[psn as usize].saturating_add(sub);
            } else {
                roots.push(s as u32);
            }
        }
        drop(sn_of_rank);

        // 3. Build children CSR.
        let mut acc = 0u32;
        for c in &mut child_first {
            acc += *c;
            *c = acc;
        }
        let mut at = child_first[..n_sn].to_vec();
        let mut children = vec![0u32; child_first[n_sn] as usize];
        for (s, &psn) in parent_sn.iter().enumerate() {
            if psn != NONE {
                let idx = at[psn as usize] as usize;
                children[idx] = s as u32;
                at[psn as usize] += 1;
            }
        }
        drop(at);

        // 4. Sort each child list and `roots` by descending `subtree_tris` so
        //    heavy subtrees are scheduled first and stack depth stays small.
        for s in 0..n_sn {
            let lo = child_first[s] as usize;
            let hi = child_first[s + 1] as usize;
            let len = hi - lo;
            if len == 2 {
                let a = children[lo];
                let b = children[lo + 1];
                if subtree_tris[b as usize] > subtree_tris[a as usize] {
                    children[lo] = b;
                    children[lo + 1] = a;
                }
            } else if len > 2 {
                children[lo..hi].sort_unstable_by(|&a, &b| subtree_tris[b as usize].cmp(&subtree_tris[a as usize]).then_with(|| a.cmp(&b)));
            }
        }
        roots.sort_unstable_by(|&a, &b| subtree_tris[b as usize].cmp(&subtree_tris[a as usize]).then_with(|| a.cmp(&b)));

        Self {
            rank_first,
            parent_sn,
            child_first,
            children,
            roots,
            subtree_tris,
            total_tris,
        }
    }

    /// Number of supernodes.
    #[inline]
    pub fn n_supernodes(&self) -> usize {
        self.parent_sn.len()
    }

    /// Whether the underlying hierarchy is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parent_sn.is_empty()
    }

    /// Total number of ranks covered by this decomposition.
    #[inline]
    pub fn n_ranks(&self) -> usize {
        *self.rank_first.last().unwrap_or(&0) as usize
    }

    /// First elimination rank owned by supernode `sn`.
    #[inline(always)]
    pub fn first_rank(&self, sn: u32) -> u32 {
        self.rank_first[sn as usize]
    }

    /// Exclusive end elimination rank owned by supernode `sn`.
    #[inline(always)]
    pub fn end_rank(&self, sn: u32) -> u32 {
        self.rank_first[sn as usize + 1]
    }

    /// Last (highest) elimination rank owned by supernode `sn`.
    #[inline(always)]
    pub fn last_rank(&self, sn: u32) -> u32 {
        self.rank_first[sn as usize + 1] - 1
    }

    /// Contiguous rank interval owned by supernode `sn`.
    #[inline(always)]
    pub fn rank_range(&self, sn: u32) -> Range<u32> {
        self.rank_first[sn as usize]..self.rank_first[sn as usize + 1]
    }

    /// Number of consecutive ranks owned by supernode `sn` (`>= 1`).
    #[inline(always)]
    pub fn width(&self, sn: u32) -> usize {
        (self.rank_first[sn as usize + 1] - self.rank_first[sn as usize]) as usize
    }

    /// Shared upper separator `U = h.up(last_rank(sn))` of supernode `sn`.
    #[inline(always)]
    pub fn separator<'a>(&self, h: &'a Hierarchy, sn: u32) -> &'a [u32] {
        h.up(self.last_rank(sn))
    }

    /// Dense frontal matrix order `F = width(sn) + separator(h, sn).len()`.
    #[inline(always)]
    pub fn frontal_size(&self, h: &Hierarchy, sn: u32) -> usize {
        self.width(sn) + self.separator(h, sn).len()
    }

    /// Contiguous upward-arc index slice owned by supernode `sn` in `h.up_head`.
    #[inline(always)]
    pub fn arc_range(&self, h: &Hierarchy, sn: u32) -> Range<usize> {
        let lo = self.rank_first[sn as usize] as usize;
        let hi = self.rank_first[sn as usize + 1] as usize;
        h.up_first[lo] as usize..h.up_first[hi] as usize
    }

    /// Parent supernode ID, or [`NONE`] if `sn` is a root supernode.
    #[inline(always)]
    pub fn parent(&self, sn: u32) -> u32 {
        self.parent_sn[sn as usize]
    }

    /// Child supernode IDs of `sn`, ordered by descending `subtree_tris`.
    #[inline(always)]
    pub fn children(&self, sn: u32) -> &[u32] {
        let lo = self.child_first[sn as usize] as usize;
        let hi = self.child_first[sn as usize + 1] as usize;
        &self.children[lo..hi]
    }

    /// Root supernode IDs, ordered by descending `subtree_tris`.
    #[inline(always)]
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// Lower triangles eliminated in `sn`'s subtree (including `sn`), saturating at `u32::MAX`.
    #[inline(always)]
    pub fn subtree_tris(&self, sn: u32) -> u64 {
        u64::from(self.subtree_tris[sn as usize])
    }

    /// Exact total lower triangles across all connected components.
    #[inline]
    pub fn total_tris(&self) -> u64 {
        self.total_tris
    }

    /// Maps an elimination rank back to its owning supernode ID in `O(log S)`.
    pub fn supernode_of(&self, rank: u32) -> u32 {
        debug_assert!((rank as usize) < self.n_ranks());
        (self.rank_first.partition_point(|&r| r <= rank) - 1) as u32
    }

    /// Heap memory footprint in bytes.
    pub fn bytes(&self) -> usize {
        self.rank_first.len() * 4
            + self.parent_sn.len() * 4
            + self.child_first.len() * 4
            + self.children.len() * 4
            + self.roots.len() * 4
            + self.subtree_tris.len() * 4
    }

    /// Computes summary statistics for diagnostics and benchmarking.
    pub fn stats(&self, h: &Hierarchy) -> SupernodeStats {
        let mut st = SupernodeStats {
            n_ranks: self.n_ranks(),
            n_supernodes: self.n_supernodes(),
            n_roots: self.roots.len(),
            bytes: self.bytes(),
            ..SupernodeStats::default()
        };
        for s in 0..self.n_supernodes() as u32 {
            let k = self.width(s);
            let m = self.separator(h, s).len();
            let f = k + m;
            let own = choose3(f as u64) - choose3(m as u64);
            st.max_width = st.max_width.max(k);
            st.max_separator = st.max_separator.max(m);
            st.max_frontal = st.max_frontal.max(f);
            st.total_tris += own;
            if k >= 2 {
                st.tris_width_ge_2 += own;
            }
            if k >= 8 {
                st.tris_width_ge_8 += own;
            }
        }
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{JunctionEdges, Junctions, OrderParams, junction_hierarchy, junction_order};

    fn make_hierarchy(n: usize, edges: &[(u32, u32)], order: &[u32]) -> Hierarchy {
        let coords = vec![[0i32, 0]; n];
        let mut from = Vec::with_capacity(edges.len());
        let mut to = Vec::with_capacity(edges.len());
        let mut lists = vec![Vec::new(); n];
        for &(a, b) in edges {
            let e = from.len() as u32;
            from.push(a);
            to.push(b);
            lists[a as usize].push(e * 2);
            lists[b as usize].push(e * 2 + 1);
        }
        let mut first_out = vec![0u32];
        let mut arc_de = Vec::new();
        for l in lists {
            arc_de.extend(l);
            first_out.push(arc_de.len() as u32);
        }
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 { from: &from, to: &to },
        };
        junction_hierarchy(&j, order).unwrap()
    }

    fn verify_invariants(h: &Hierarchy, tree: &SupernodeTree) {
        let n = h.n_states();
        assert_eq!(tree.n_ranks(), n);
        assert_eq!(tree.rank_first[0], 0);
        assert_eq!(*tree.rank_first.last().unwrap() as usize, n);
        assert_eq!(tree.child_first[0], 0);
        assert_eq!(*tree.child_first.last().unwrap() as usize, tree.children.len());

        let mut total_children = 0usize;
        let mut total_arcs = 0usize;
        for s in 0..tree.n_supernodes() as u32 {
            let r = tree.rank_range(s);
            assert!(r.start < r.end);
            let k = tree.width(s);
            let sep = tree.separator(h, s);
            let f = tree.frontal_size(h, s);
            assert_eq!(f, k + sep.len());
            for x in r.clone() {
                assert_eq!(tree.supernode_of(x), s);
                let expected: Vec<u32> = (x + 1..r.end).chain(sep.iter().copied()).collect();
                assert_eq!(h.up(x), expected.as_slice());
            }
            let ar = tree.arc_range(h, s);
            assert_eq!(ar.len(), tri_row_start(f, k));
            total_arcs += ar.len();

            let p = tree.parent(s);
            if p == NONE {
                assert!(tree.roots().contains(&s));
            } else {
                assert!(p > s);
                assert!(tree.children(p).contains(&s));
            }
            let ch = tree.children(s);
            total_children += ch.len();
            for pair in ch.windows(2) {
                assert!(tree.subtree_tris(pair[0]) >= tree.subtree_tris(pair[1]));
            }
        }
        assert_eq!(total_arcs, h.n_arcs());
        assert_eq!(total_children + tree.roots().len(), tree.n_supernodes());

        let direct_tris: u64 = (0..n as u32)
            .map(|x| {
                let d = h.up(x).len() as u64;
                d * d.saturating_sub(1) / 2
            })
            .sum();
        assert_eq!(tree.total_tris(), direct_tris);
        assert_eq!(tree.stats(h).total_tris, direct_tris);
    }

    #[test]
    fn empty_single_and_disconnected_graphs() {
        let empty = make_hierarchy(0, &[], &[]);
        let t = SupernodeTree::new(&empty);
        assert!(t.is_empty());
        assert_eq!(t.n_supernodes(), 0);
        assert_eq!(t.roots().len(), 0);
        assert_eq!(t.total_tris(), 0);

        let single = make_hierarchy(1, &[], &[0]);
        let t = SupernodeTree::new(&single);
        assert_eq!(t.n_supernodes(), 1);
        assert_eq!(t.roots(), &[0]);
        verify_invariants(&single, &t);

        let edges = vec![(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3), (5, 6), (6, 7)];
        let h = make_hierarchy(8, &edges, &[0, 1, 2, 3, 4, 5, 6, 7]);
        let t = SupernodeTree::new(&h);
        assert_eq!(t.roots().len(), 3);
        assert_eq!(t.width(0), 4, "complete K4 merges into one supernode");
        verify_invariants(&h, &t);
    }

    #[test]
    fn side_children_merge_into_relaxed_supernode() {
        let h = make_hierarchy(4, &[(0, 2), (0, 3), (1, 2), (1, 3), (2, 3)], &[0, 1, 2, 3]);
        let t = SupernodeTree::new(&h);
        assert_eq!(t.n_supernodes(), 2);
        assert_eq!(t.rank_range(0), 0..1);
        assert_eq!(t.rank_range(1), 1..4);
        assert_eq!(t.parent(0), 1);
        assert_eq!(t.children(1), &[0]);
        verify_invariants(&h, &t);
    }

    #[test]
    fn grid_nested_dissection_invariants() {
        let side = 12usize;
        let mut coords = Vec::with_capacity(side * side);
        let mut from = Vec::new();
        let mut to = Vec::new();
        let mut lists = vec![Vec::new(); side * side];
        for y in 0..side {
            for x in 0..side {
                coords.push([(x as i32) * 1000, (y as i32) * 1000]);
            }
        }
        let mut add = |a: u32, b: u32| {
            let e = from.len() as u32;
            from.push(a);
            to.push(b);
            lists[a as usize].push(e * 2);
            lists[b as usize].push(e * 2 + 1);
        };
        for y in 0..side {
            for x in 0..side {
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    add(v, v + 1);
                }
                if y + 1 < side {
                    add(v, v + side as u32);
                }
            }
        }
        let mut first_out = vec![0u32];
        let mut arc_de = Vec::new();
        for l in lists {
            arc_de.extend(l);
            first_out.push(arc_de.len() as u32);
        }
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 { from: &from, to: &to },
        };
        let order = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &order).unwrap();
        let t = SupernodeTree::new(&h);
        verify_invariants(&h, &t);
        let st = t.stats(&h);
        assert!(st.max_width >= 2);
        assert!(st.tris_width_ge_2 > 0);
    }
}
