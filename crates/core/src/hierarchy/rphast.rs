//! Node-level Restricted PHAST (RPHAST) on the junction CCH (`SWHIER04` + `SWWGHT04`, #276).
//!
//! Given a set of `N` target junctions, [`NodeTargetSelection`] extracts the
//! union of their elimination-tree ancestors (`G_T`), ordered descending by CCH
//! rank, and packs the downward arcs (`y -> x`, `y > x`) into dense, cache-local
//! CSR arrays indexed by `0..|G_T|`.
//!
//! By CCH chordality, every upward neighbor `y` of any `x in G_T` is also in
//! `G_T` with strictly higher rank (lower dense index). A single linear sweep
//! over `0..|G_T|` therefore propagates exact upward-then-downward shortest path
//! distances from one source (or a batch of 4 sources simultaneously for SIMD
//! amortization) to all `N` targets in one cache-friendly pass.
//!
//! All distance accumulation runs in `f64` and rounds down to `f32` via
//! [`f32_down`] at readout, preserving exact admissibility (`<=` true
//! shortest-path cost) on both `U16` and `F32` customized `Potentials`.

use super::Hierarchy;
use super::customize::{Potentials, f32_down};
use super::weights::{self, ArcWeights};
use crate::cost::INF;
use crate::graph::NONE;
use crate::search::{MAX_BYTES_KEPT, SearchControl, SearchStopped, WorkBatch};

/// Compact open-addressed `u32 -> u32` map for sparse rank sets (`O(|G_T|)`
/// memory regardless of total graph size).
#[derive(Clone)]
pub(crate) struct RankMap {
    keys: Vec<u32>,
    vals: Vec<u32>,
    mask: usize,
}

impl RankMap {
    pub(crate) fn with_capacity(expected: usize) -> Self {
        let cap = (expected.saturating_mul(2).max(16)).next_power_of_two();
        Self {
            keys: vec![NONE; cap],
            vals: vec![NONE; cap],
            mask: cap - 1,
        }
    }

    #[inline(always)]
    fn slot(key: u32, mask: usize) -> usize {
        (key.wrapping_mul(0x9E37_79B9) as usize) & mask
    }

    #[inline]
    pub(crate) fn get(&self, key: u32) -> u32 {
        let mut i = Self::slot(key, self.mask);
        loop {
            let k = self.keys[i];
            if k == key {
                return self.vals[i];
            }
            if k == NONE {
                return NONE;
            }
            i = (i + 1) & self.mask;
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, key: u32, val: u32) {
        let mut i = Self::slot(key, self.mask);
        loop {
            let k = self.keys[i];
            if k == NONE || k == key {
                self.keys[i] = key;
                self.vals[i] = val;
                return;
            }
            i = (i + 1) & self.mask;
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        (self.keys.capacity() + self.vals.capacity()) * 4
    }
}

#[derive(Clone, Copy)]
struct ScratchSlot {
    stamp: u32,
    key: u32,
    val: u32,
}

/// Reusable, growable, `O(1)`-clear open-addressed `u32 -> u32` map for sparse
/// per-query rank sets (`O(touched)` memory regardless of total graph size).
#[derive(Clone)]
pub(crate) struct ScratchRankMap {
    slots: Vec<ScratchSlot>,
    mask: usize,
    len: usize,
    cur: u32,
}

impl Default for ScratchRankMap {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            mask: 0,
            len: 0,
            cur: 1,
        }
    }
}

impl ScratchRankMap {
    #[inline(always)]
    fn slot(key: u32, mask: usize) -> usize {
        (key.wrapping_mul(0x9E37_79B9) as usize) & mask
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
        if self.slots.is_empty() {
            return;
        }
        self.cur = self.cur.wrapping_add(1);
        if self.cur == 0 {
            for s in &mut self.slots {
                s.stamp = 0;
            }
            self.cur = 1;
        }
    }

    #[cold]
    fn grow(&mut self) {
        let new_cap = self.slots.len().saturating_mul(2).max(64);
        let old_slots = std::mem::replace(&mut self.slots, vec![ScratchSlot { stamp: 0, key: 0, val: 0 }; new_cap]);
        let old_cur = self.cur;
        let mask = new_cap - 1;
        self.mask = mask;
        self.cur = 1;
        for s in old_slots {
            if s.stamp == old_cur {
                let mut i = Self::slot(s.key, mask);
                while self.slots[i].stamp == 1 {
                    i = (i + 1) & mask;
                }
                self.slots[i] = ScratchSlot {
                    stamp: 1,
                    key: s.key,
                    val: s.val,
                };
            }
        }
    }

    #[inline]
    pub(crate) fn get(&self, key: u32) -> u32 {
        if self.len == 0 {
            return NONE;
        }
        let cur = self.cur;
        let mask = self.mask;
        let mut i = Self::slot(key, mask);
        loop {
            let s = self.slots[i];
            if s.stamp != cur {
                return NONE;
            }
            if s.key == key {
                return s.val;
            }
            i = (i + 1) & mask;
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, key: u32, val: u32) {
        if (self.len + 1).saturating_mul(2) > self.slots.len() {
            self.grow();
        }
        let cur = self.cur;
        let mask = self.mask;
        let mut i = Self::slot(key, mask);
        loop {
            let s = &mut self.slots[i];
            if s.stamp != cur {
                *s = ScratchSlot { stamp: cur, key, val };
                self.len += 1;
                return;
            }
            if s.key == key {
                s.val = val;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<ScratchSlot>()
    }
}

/// Precomputed downward search subgraph `G_T` for a fixed set of `N` targets
/// on a [`Potentials`] instance.
pub struct NodeTargetSelection {
    /// Selected CCH ranks in strictly descending order (`0..K`).
    ranks: Vec<u32>,
    /// Maps selected rank -> dense index `0..K` (`NONE` if not selected).
    rank_pos: RankMap,
    /// Incoming downward arc CSR offsets per dense node `0..K` (len `K + 1`).
    first_in: Vec<u32>,
    /// Source dense node index (`< i`) for each finite incoming downward arc.
    in_from: Vec<u32>,
    /// Downward arc weight (`y -> x`) for each finite incoming downward arc.
    in_weight: Vec<f32>,
    /// Dense node index `0..K` for each requested target (len `N`).
    target_pos: Vec<u32>,
}

impl NodeTargetSelection {
    /// Builds the restricted downward subgraph for target junctions `targets`.
    pub fn new(p: &Potentials, targets: &[u32]) -> Self {
        let h = &*p.topology;
        if targets.is_empty() {
            return Self {
                ranks: Vec::new(),
                rank_pos: RankMap::with_capacity(0),
                first_in: vec![0],
                in_from: Vec::new(),
                in_weight: Vec::new(),
                target_pos: Vec::new(),
            };
        }

        // Collect unique elimination-tree ancestors of all target junctions.
        let mut seen = std::collections::HashSet::with_capacity(targets.len().saturating_mul(16).min(h.n_states()));
        let mut ranks = Vec::with_capacity(targets.len().saturating_mul(16).min(h.n_states()));
        for &v in targets {
            let mut x = h.rank[v as usize];
            while x != NONE && seen.insert(x) {
                ranks.push(x);
                x = h.parent[x as usize];
            }
        }
        drop(seen);

        // Sort strictly descending by CCH rank so every higher neighbor `y > x`
        // appears at a strictly smaller dense index `pos[y] < pos[x]`.
        ranks.sort_unstable_by(|a, b| b.cmp(a));
        let k = ranks.len();
        let mut rank_pos = RankMap::with_capacity(k);
        for (i, &r) in ranks.iter().enumerate() {
            rank_pos.insert(r, i as u32);
        }

        let mut first_in = Vec::with_capacity(k + 1);
        first_in.push(0u32);
        let mut in_from = Vec::with_capacity(k.saturating_mul(6));
        let mut in_weight = Vec::with_capacity(k.saturating_mul(6));

        match &p.down {
            ArcWeights::U16(down) => {
                for (i, &x) in ranks.iter().enumerate() {
                    let lo = h.up_first[x as usize] as usize;
                    let ups = h.up(x);
                    for (&y, &code) in ups.iter().zip(&down[lo..lo + ups.len()]) {
                        if code != weights::NO_WAY {
                            let from = rank_pos.get(y);
                            debug_assert!(from != NONE && (from as usize) < i);
                            in_from.push(from);
                            in_weight.push(weights::decode(code));
                        }
                    }
                    first_in.push(in_from.len() as u32);
                }
            }
            ArcWeights::F32(down) => {
                for (i, &x) in ranks.iter().enumerate() {
                    let lo = h.up_first[x as usize] as usize;
                    let ups = h.up(x);
                    for (&y, &w) in ups.iter().zip(&down[lo..lo + ups.len()]) {
                        if w.is_finite() {
                            let from = rank_pos.get(y);
                            debug_assert!(from != NONE && (from as usize) < i);
                            in_from.push(from);
                            in_weight.push(w);
                        }
                    }
                    first_in.push(in_from.len() as u32);
                }
            }
        }

        let target_pos = targets.iter().map(|&v| rank_pos.get(h.rank[v as usize])).collect();

        Self {
            ranks,
            rank_pos,
            first_in,
            in_from,
            in_weight,
            target_pos,
        }
    }

    /// Number of targets in this selection (`N`).
    pub fn n_targets(&self) -> usize {
        self.target_pos.len()
    }

    /// Number of selected hierarchy nodes (`|G_T|`).
    pub fn n_selected_nodes(&self) -> usize {
        self.ranks.len()
    }

    /// Number of finite downward arcs in the restricted subgraph.
    pub fn n_selected_arcs(&self) -> usize {
        self.in_from.len()
    }

    /// Heap memory held by this target selection in bytes.
    pub fn bytes(&self) -> usize {
        self.ranks.capacity() * 4
            + self.rank_pos.bytes()
            + self.first_in.capacity() * 4
            + self.in_from.capacity() * 4
            + self.in_weight.capacity() * 4
            + self.target_pos.capacity() * 4
    }
}

/// Reusable scratch space for node-level RPHAST one-to-many and many-to-many queries.
#[derive(Default)]
pub struct NodeRphastQuery {
    /// Maps touched forward CCH rank -> dense index in `fwd_dist`.
    fwd_pos: ScratchRankMap,
    /// Forward upward climb distances indexed by dense forward slot.
    fwd_dist: Vec<f64>,
    /// Ancestors touched during the current forward climb (sorted ascending).
    ancestors: Vec<u32>,
    /// Dense single-source downward sweep buffer (len `K`).
    dist1: Vec<f64>,
    /// Dense 4-source batched downward sweep buffer (len `K`).
    dist4: Vec<[f64; 4]>,
}

#[inline(always)]
fn relax_up_u16(fwd_pos: &ScratchRankMap, fwd_dist: &mut [f64], h: &Hierarchy, up: &[u16], x: u32, b: f64) {
    let first = h.up_first[x as usize] as usize;
    let ups = h.up(x);
    for (&y, &code) in ups.iter().zip(&up[first..first + ups.len()]) {
        if code != weights::NO_WAY {
            let y_idx = fwd_pos.get(y);
            if y_idx != NONE {
                let cand = b + f64::from(weights::decode(code));
                let slot = &mut fwd_dist[y_idx as usize];
                if cand < *slot {
                    *slot = cand;
                }
            }
        }
    }
}

#[inline(always)]
fn relax_up_f32(fwd_pos: &ScratchRankMap, fwd_dist: &mut [f64], h: &Hierarchy, up: &[f32], x: u32, b: f64) {
    let first = h.up_first[x as usize] as usize;
    let ups = h.up(x);
    for (&y, &w) in ups.iter().zip(&up[first..first + ups.len()]) {
        if w.is_finite() {
            let y_idx = fwd_pos.get(y);
            if y_idx != NONE {
                let cand = b + f64::from(w);
                let slot = &mut fwd_dist[y_idx as usize];
                if cand < *slot {
                    *slot = cand;
                }
            }
        }
    }
}

impl NodeRphastQuery {
    /// Runs the upward forward climb from `seeds` (`(junction, init_cost)`),
    /// populating `self.ancestors` (ascending by rank), `self.fwd_pos`, and
    /// `self.fwd_dist`, charging `work` per expanded ancestor.
    fn climb_up(&mut self, p: &Potentials, seeds: &[(u32, f32)], work: &mut WorkBatch<'_>, settled: &mut usize) -> Result<(), SearchStopped> {
        let h = &*p.topology;
        if self.fwd_pos.bytes() > MAX_BYTES_KEPT {
            self.fwd_pos = ScratchRankMap::default();
        } else {
            self.fwd_pos.clear();
        }
        self.fwd_dist.clear();
        self.ancestors.clear();
        for &(v, cost) in seeds {
            if !cost.is_finite() {
                continue;
            }
            let r = h.rank[v as usize];
            let mut x = r;
            while x != NONE && self.fwd_pos.get(x) == NONE {
                let idx = self.fwd_dist.len() as u32;
                self.fwd_pos.insert(x, idx);
                self.fwd_dist.push(f64::INFINITY);
                self.ancestors.push(x);
                x = h.parent[x as usize];
            }
            let r_idx = self.fwd_pos.get(r) as usize;
            let c = f64::from(cost);
            if c < self.fwd_dist[r_idx] {
                self.fwd_dist[r_idx] = c;
            }
        }
        self.ancestors.sort_unstable();
        match &p.up {
            ArcWeights::U16(up) => {
                for &x in &self.ancestors {
                    if let Some(reason) = work.settle(*settled) {
                        return Err(reason);
                    }
                    *settled += 1;
                    let b = self.fwd_dist[self.fwd_pos.get(x) as usize];
                    if b.is_finite() {
                        relax_up_u16(&self.fwd_pos, &mut self.fwd_dist, h, up, x, b);
                    }
                }
            }
            ArcWeights::F32(up) => {
                for &x in &self.ancestors {
                    if let Some(reason) = work.settle(*settled) {
                        return Err(reason);
                    }
                    *settled += 1;
                    let b = self.fwd_dist[self.fwd_pos.get(x) as usize];
                    if b.is_finite() {
                        relax_up_f32(&self.fwd_pos, &mut self.fwd_dist, h, up, x, b);
                    }
                }
            }
        }
        Ok(())
    }

    fn one_to_many_seeds_inner(
        &mut self,
        p: &Potentials,
        sel: &NodeTargetSelection,
        seeds: &[(u32, f32)],
        out: &mut [f32],
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(), SearchStopped> {
        assert_eq!(out.len(), sel.n_targets());
        let k = sel.ranks.len();
        if k == 0 {
            return Ok(());
        }
        self.climb_up(p, seeds, work, settled)?;
        self.dist1.clear();
        self.dist1.resize(k, f64::INFINITY);

        let mut min_active = k;
        for &x in &self.ancestors {
            let b = self.fwd_dist[self.fwd_pos.get(x) as usize];
            if b.is_finite() {
                let pos = sel.rank_pos.get(x);
                if pos != NONE {
                    let idx = pos as usize;
                    self.dist1[idx] = b;
                    if idx < min_active {
                        min_active = idx;
                    }
                }
            }
        }

        if min_active < k {
            let first_in = &sel.first_in;
            let in_from = &sel.in_from;
            let in_weight = &sel.in_weight;
            let dist = &mut self.dist1;
            for i in min_active..k {
                if let Some(reason) = work.settle(*settled) {
                    return Err(reason);
                }
                *settled += 1;
                let mut d = dist[i];
                let lo = first_in[i] as usize;
                let hi = first_in[i + 1] as usize;
                for e in lo..hi {
                    let cand = dist[in_from[e] as usize] + f64::from(in_weight[e]);
                    if cand < d {
                        d = cand;
                    }
                }
                dist[i] = d;
            }
        }

        for (dst, &pos) in out.iter_mut().zip(&sel.target_pos) {
            let v = self.dist1[pos as usize];
            *dst = if v.is_finite() { f32_down(v) } else { INF };
        }
        Ok(())
    }

    /// Computes exact CCH node distances from a single source junction `src` to
    /// all targets in `sel`, writing `sel.n_targets()` values into `out`.
    pub fn one_to_many(&mut self, p: &Potentials, sel: &NodeTargetSelection, src: u32, out: &mut [f32]) {
        self.one_to_many_seeds(p, sel, &[(src, 0.0)], out);
    }

    /// Computes exact CCH node distances from weighted source junction seeds
    /// `seeds` to all targets in `sel`, writing `sel.n_targets()` values into `out`.
    pub fn one_to_many_seeds(&mut self, p: &Potentials, sel: &NodeTargetSelection, seeds: &[(u32, f32)], out: &mut [f32]) {
        let control = SearchControl::unlimited();
        let mut work = control.batch();
        let mut settled = 0usize;
        self.one_to_many_seeds_inner(p, sel, seeds, out, &mut work, &mut settled)
            .expect("uncontrolled query never stops");
    }

    /// Computes the full `M × N` row-major node-distance table from `srcs` to
    /// `sel`, processing 4 sources per downward sweep to amortize graph reads.
    pub fn many_to_many(&mut self, p: &Potentials, sel: &NodeTargetSelection, srcs: &[u32]) -> Vec<f32> {
        let seeds: Vec<[(u32, f32); 1]> = srcs.iter().map(|&v| [(v, 0.0)]).collect();
        let slices: Vec<&[(u32, f32)]> = seeds.iter().map(|s| s.as_slice()).collect();
        self.many_to_many_seeds(p, sel, &slices)
    }

    /// Computes the full `M × N` row-major table from multi-seed sources.
    pub fn many_to_many_seeds(&mut self, p: &Potentials, sel: &NodeTargetSelection, srcs: &[&[(u32, f32)]]) -> Vec<f32> {
        self.many_to_many_seeds_controlled(p, sel, srcs, &SearchControl::unlimited())
            .expect("uncontrolled query never stops")
    }

    /// Like [`many_to_many_seeds`](Self::many_to_many_seeds), honouring
    /// cancellation, `max_settled`, and shared `WorkBudget` limits.
    pub fn many_to_many_seeds_controlled(
        &mut self,
        p: &Potentials,
        sel: &NodeTargetSelection,
        srcs: &[&[(u32, f32)]],
        control: &SearchControl,
    ) -> Result<Vec<f32>, SearchStopped> {
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        let m = srcs.len();
        let n = sel.n_targets();
        let mut out = vec![INF; m * n];
        let k = sel.ranks.len();
        if m == 0 || n == 0 || k == 0 {
            return Ok(out);
        }

        let mut settled = 0usize;
        let mut work = control.batch();

        let mut row = 0;
        while row + 4 <= m {
            if let Some(reason) = control.stop(settled) {
                return Err(reason);
            }
            self.dist4.clear();
            self.dist4.resize(k, [f64::INFINITY; 4]);
            let mut min_active = k;
            for lane in 0..4 {
                self.climb_up(p, srcs[row + lane], &mut work, &mut settled)?;
                for &x in &self.ancestors {
                    let b = self.fwd_dist[self.fwd_pos.get(x) as usize];
                    if b.is_finite() {
                        let pos = sel.rank_pos.get(x);
                        if pos != NONE {
                            let idx = pos as usize;
                            self.dist4[idx][lane] = b;
                            if idx < min_active {
                                min_active = idx;
                            }
                        }
                    }
                }
            }
            if min_active < k {
                let first_in = &sel.first_in;
                let in_from = &sel.in_from;
                let in_weight = &sel.in_weight;
                let dist = &mut self.dist4;
                for i in min_active..k {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    let mut cur = dist[i];
                    let lo = first_in[i] as usize;
                    let hi = first_in[i + 1] as usize;
                    for e in lo..hi {
                        let w = f64::from(in_weight[e]);
                        let src_row = dist[in_from[e] as usize];
                        for lane in 0..4 {
                            cur[lane] = cur[lane].min(src_row[lane] + w);
                        }
                    }
                    dist[i] = cur;
                }
            }
            for lane in 0..4 {
                let dst_row = &mut out[(row + lane) * n..(row + lane + 1) * n];
                for (dst, &pos) in dst_row.iter_mut().zip(&sel.target_pos) {
                    let v = self.dist4[pos as usize][lane];
                    *dst = if v.is_finite() { f32_down(v) } else { INF };
                }
            }
            row += 4;
        }

        while row < m {
            if let Some(reason) = control.stop(settled) {
                return Err(reason);
            }
            let dst_row = &mut out[row * n..(row + 1) * n];
            self.one_to_many_seeds_inner(p, sel, srcs[row], dst_row, &mut work, &mut settled)?;
            row += 1;
        }

        drop(work);
        Ok(out)
    }

    /// Bytes of scratch currently held.
    pub fn bytes(&self) -> usize {
        self.fwd_pos.bytes() + self.fwd_dist.capacity() * 8 + self.ancestors.capacity() * 4 + self.dist1.capacity() * 8 + self.dist4.capacity() * 32
    }

    /// Releases oversized scratch buffers.
    pub fn trim(&mut self) {
        if self.bytes() > MAX_BYTES_KEPT {
            *self = Self::default();
        }
    }
}
