//! Compact open-addressed `u32 -> u32` rank maps shared across node RPHAST,
//! turn-table RPHAST, and direct turn-table CCH queries.

use crate::graph::NONE;

/// Initial power-of-2 capacity of [`CompactRankMap`] (2,048 × 8 bytes = 16 KiB
/// per direction, 32 KiB combined — L1D cache resident on both x86 and ARM).
pub(crate) const RANK_MAP_INITIAL_CAP: usize = 2048;

#[inline(always)]
fn low_slot(key: u32, mask: usize) -> usize {
    (key.wrapping_mul(0x9E37_79B9) as usize) & mask
}

#[inline(always)]
fn hash_rank(x: u32, shift: u32) -> usize {
    (x.wrapping_mul(0x9E37_79B1) >> shift) as usize
}

/// Fixed-capacity open-addressed `u32 -> u32` map for sparse rank sets (`O(|G_T|)`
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

    #[inline]
    pub(crate) fn get(&self, key: u32) -> u32 {
        let mut i = low_slot(key, self.mask);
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
        let mut i = low_slot(key, self.mask);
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
                let mut i = low_slot(s.key, mask);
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
        let mut i = low_slot(key, mask);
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
        let mut i = low_slot(key, mask);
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

/// Reusable open-addressed map `rank (u32) -> slot value (u32)` cleared in
/// `O(touched)` time without linear-probe tombstone hazards, keeping a compact
/// 16 KiB baseline allocation across queries via [`Self::trim`].
#[derive(Default)]
pub(crate) struct CompactRankMap {
    /// `(rank, val)` with `rank == NONE` for empty buckets. Always empty or power-of-2.
    entries: Vec<(u32, u32)>,
    /// Occupied bucket indices in `entries`, enabling `O(touched)` clear and rehash.
    touched: Vec<u32>,
    /// Right shift `32 - log2(entries.len())` for Fibonacci hashing.
    shift: u32,
}

impl CompactRankMap {
    #[inline(always)]
    pub(crate) fn get(&self, rank: u32) -> u32 {
        let len = self.entries.len();
        if len == 0 {
            return NONE;
        }
        let mask = len - 1;
        let mut idx = hash_rank(rank, self.shift);
        loop {
            let (k, v) = self.entries[idx];
            if k == rank {
                return v;
            }
            if k == NONE {
                return NONE;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, rank: u32, val: u32) {
        debug_assert_ne!(rank, NONE);
        if self.entries.is_empty() {
            self.entries = vec![(NONE, NONE); RANK_MAP_INITIAL_CAP];
            self.shift = 32 - RANK_MAP_INITIAL_CAP.trailing_zeros();
        } else if (self.touched.len() + 1) * 2 > self.entries.len() {
            self.grow();
        }
        let mask = self.entries.len() - 1;
        let mut idx = hash_rank(rank, self.shift);
        loop {
            let k = self.entries[idx].0;
            if k == NONE {
                self.entries[idx] = (rank, val);
                self.touched.push(idx as u32);
                return;
            }
            if k == rank {
                self.entries[idx].1 = val;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let new_cap = (self.entries.len() * 2).max(RANK_MAP_INITIAL_CAP);
        let new_shift = 32 - new_cap.trailing_zeros();
        let mut next = vec![(NONE, NONE); new_cap];
        let mask = new_cap - 1;
        for slot_idx in &mut self.touched {
            let (k, v) = self.entries[*slot_idx as usize];
            let mut idx = hash_rank(k, new_shift);
            while next[idx].0 != NONE {
                idx = (idx + 1) & mask;
            }
            next[idx] = (k, v);
            *slot_idx = idx as u32;
        }
        self.entries = next;
        self.shift = new_shift;
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        for &idx in &self.touched {
            self.entries[idx as usize] = (NONE, NONE);
        }
        self.touched.clear();
    }

    pub(crate) fn trim(&mut self) {
        self.clear();
        if self.entries.len() > RANK_MAP_INITIAL_CAP {
            self.entries = vec![(NONE, NONE); RANK_MAP_INITIAL_CAP];
            self.shift = 32 - RANK_MAP_INITIAL_CAP.trailing_zeros();
        }
        if self.touched.capacity() > RANK_MAP_INITIAL_CAP {
            self.touched.shrink_to(RANK_MAP_INITIAL_CAP);
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(u32, u32)>() + self.touched.capacity() * std::mem::size_of::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_map_reuse_growth_clear_and_trim() {
        let mut map = CompactRankMap::default();
        assert_eq!(map.bytes(), 0);
        assert_eq!(map.get(42), NONE);

        // First insert allocates compact RANK_MAP_INITIAL_CAP-slot table.
        map.insert(7, 100);
        assert_eq!(map.entries.len(), RANK_MAP_INITIAL_CAP);
        assert_eq!(map.get(7), 100);
        assert_eq!(map.get(8), NONE);

        // Update existing key without duplicating touched entries.
        map.insert(7, 200);
        assert_eq!(map.get(7), 200);
        assert_eq!(map.touched.len(), 1);

        // Clear and verify reuse without reallocation.
        let ptr_before = map.entries.as_ptr();
        map.clear();
        assert_eq!(map.get(7), NONE);
        assert_eq!(map.entries.as_ptr(), ptr_before);

        // Grow past 50% load factor (> 2048 entries) with scattered ranks.
        let count = 5000u32;
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            map.insert(rank, i);
        }
        assert!(map.entries.len() > RANK_MAP_INITIAL_CAP);
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            assert_eq!(map.get(rank), i);
        }
        assert_eq!(map.get(0), NONE);

        // Clear removes every inserted key (zero probe leaks).
        map.clear();
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            assert_eq!(map.get(rank), NONE);
        }

        // Trim shrinks oversized table back to RANK_MAP_INITIAL_CAP.
        map.trim();
        assert_eq!(map.entries.len(), RANK_MAP_INITIAL_CAP);
        assert!(map.bytes() <= 64 * 1024);
    }

    #[test]
    fn fixed_and_scratch_rank_maps_roundtrip_and_clear() {
        let mut fixed = RankMap::with_capacity(12);
        for i in 0..12u32 {
            fixed.insert(i * 17 + 1, i + 10);
        }
        for i in 0..12u32 {
            assert_eq!(fixed.get(i * 17 + 1), i + 10);
        }
        assert_eq!(fixed.get(999), NONE);

        let mut scratch = ScratchRankMap::default();
        assert_eq!(scratch.get(1), NONE);
        for i in 0..100u32 {
            scratch.insert(i * 31 + 5, i);
        }
        for i in 0..100u32 {
            assert_eq!(scratch.get(i * 31 + 5), i);
        }
        scratch.clear();
        assert_eq!(scratch.get(5), NONE);

        // Generation counter wraparound must still reset all slots cleanly.
        scratch.cur = u32::MAX;
        scratch.insert(42, 7);
        assert_eq!(scratch.get(42), 7);
        scratch.clear();
        assert_eq!(scratch.cur, 1);
        assert_eq!(scratch.get(42), NONE);
    }
}
