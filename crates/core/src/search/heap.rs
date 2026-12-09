//! The searches' queues (#270).
//!
//! `Oct` is an 8-ary min-heap with its keys apart from what they carry. A
//! node's eight children's keys sit together in one 32-byte block, so a pop
//! reads one block a level, finds its least key without a branch, and moves
//! a payload only along the path it takes; the tree is a third shallower
//! than a 4-ary heap's. The block past the last key is padded with infinity
//! so no level needs a bounds check: padding sorts after any real key, and
//! a key sinking never passes a child equal to it. `rekey` lets A* change
//! its estimate mid-search.
//!
//! Trees and the isochrone's bounds queue a direction alone, so a level's
//! payloads take 32 bytes too. (A radix heap on the keys' bits, for those
//! searches whose keys never fall, came out slower than this on Missouri's
//! trees, #270.)
//!
//! Entries with equal keys come out in an order of the heap's own.

/// What a direction's queue entry is ordered by: never NaN.
pub(crate) trait Keyed: Copy {
    fn key(&self) -> f32;
}

/// Eight keys, a node's children, in one 32-byte block.
#[derive(Clone, Copy)]
#[repr(align(32))]
struct Block([f32; 8]);

const PADDING: Block = Block([f32::INFINITY; 8]);

/// The children of the entry at `j` are entries `8j + 1..=8j + 8`, whose keys
/// are block `j + 1`; the root's key is the last of block 0.
const OFFSET: usize = 7;

/// The blocks `len` entries' keys take.
fn blocks(len: usize) -> usize {
    if len == 0 { 0 } else { (len - 1 + OFFSET) / 8 + 1 }
}

pub(crate) struct Oct<V> {
    keys: Vec<Block>,
    vals: Vec<V>,
}

impl<V> Default for Oct<V> {
    fn default() -> Self {
        Oct {
            keys: Vec::new(),
            vals: Vec::new(),
        }
    }
}

impl<V: Copy> Oct<V> {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.vals.len()
    }
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.vals.is_empty()
    }
    pub(crate) fn clear(&mut self) {
        // Every key slot past the last entry is padding already.
        let used = blocks(self.vals.len());
        self.keys[..used].fill(PADDING);
        self.vals.clear();
    }
    /// Entries held without growing.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.vals.capacity()
    }
    /// Bytes held, keys and payloads.
    pub(crate) fn bytes(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<Block>() + self.vals.capacity() * std::mem::size_of::<V>()
    }
    #[cfg(test)]
    pub(crate) fn reserve(&mut self, more: usize) {
        self.vals.reserve(more);
        self.keys.reserve(blocks(self.vals.len() + more).saturating_sub(self.keys.len()));
    }
    pub(crate) fn shrink_to_fit(&mut self) {
        self.keys.truncate(blocks(self.vals.len()));
        self.keys.shrink_to_fit();
        self.vals.shrink_to_fit();
    }
    #[inline(always)]
    fn key(&self, j: usize) -> f32 {
        let p = j + OFFSET;
        self.keys[p / 8].0[p % 8]
    }
    #[inline(always)]
    fn set_key(&mut self, j: usize, key: f32) {
        let p = j + OFFSET;
        self.keys[p / 8].0[p % 8] = key;
    }
    /// The entry with the least key.
    #[inline]
    pub(crate) fn peek(&self) -> Option<(f32, V)> {
        self.vals.first().map(|&v| (self.key(0), v))
    }
    /// The least key queued.
    #[inline]
    pub(crate) fn peek_key(&self) -> Option<f32> {
        (!self.vals.is_empty()).then(|| self.key(0))
    }
    #[inline]
    pub(crate) fn push(&mut self, key: f32, val: V) {
        let at = self.vals.len();
        if (at + OFFSET) / 8 == self.keys.len() {
            self.keys.push(PADDING);
        }
        self.vals.push(val);
        self.sift_up(at, key, val);
    }
    #[inline(always)]
    fn sift_up(&mut self, mut at: usize, key: f32, val: V) {
        while at > 0 {
            let parent = (at - 1) / 8;
            let k = self.key(parent);
            if k <= key {
                break;
            }
            self.set_key(at, k);
            self.vals[at] = self.vals[parent];
            at = parent;
        }
        self.set_key(at, key);
        self.vals[at] = val;
    }
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<(f32, V)> {
        let last = self.vals.pop()?;
        let n = self.vals.len();
        let top = (self.key(0), self.vals.first().copied().unwrap_or(last));
        let key = self.key(n);
        self.set_key(n, f32::INFINITY);
        if n == 0 {
            return Some((key, last));
        }
        let mut at = 0;
        // Every block holding a child is whole, padded past the last entry,
        // so a level is one block's least, with no bounds to check on it.
        while 8 * at + 1 < n {
            let block = &self.keys[at + 1].0;
            let (i, least) = least8(block);
            if key <= least {
                break;
            }
            let child = 8 * at + 1 + i;
            self.set_key(at, least);
            self.vals[at] = self.vals[child];
            at = child;
        }
        self.set_key(at, key);
        self.vals[at] = last;
        Some(top)
    }
    /// Every entry replaced by `f` of it, keys and all, in heap order again:
    /// as if each were pushed afresh, in the order they're held.
    pub(crate) fn rekey(&mut self, mut f: impl FnMut(f32, V) -> (f32, V)) {
        for at in 0..self.vals.len() {
            let (key, val) = f(self.key(at), self.vals[at]);
            self.sift_up(at, key, val);
        }
    }
}

/// The first least of eight keys and where it is, without a branch.
#[inline(always)]
fn least8(k: &[f32; 8]) -> (usize, f32) {
    let pick = |a: (usize, f32), b: (usize, f32)| if b.1 < a.1 { b } else { a };
    let a = pick((0, k[0]), (1, k[1]));
    let b = pick((2, k[2]), (3, k[3]));
    let c = pick((4, k[4]), (5, k[5]));
    let d = pick((6, k[6]), (7, k[7]));
    pick(pick(a, b), pick(c, d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    impl Keyed for (f32, u32) {
        fn key(&self) -> f32 {
            self.0
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    /// A key's bits, in the keys' order: for keys of zero or more (not
    /// NaN), IEEE 754's bits order as the numbers do, once -0 reads as +0.
    fn bits(key: f32) -> u32 {
        if key == 0.0 { 0 } else { key.to_bits() }
    }

    /// `std`'s heap on a key's bits (keys here are never negative or NaN),
    /// then on the payload, so equal keys may come out in any order but the
    /// multiset taken must match.
    #[derive(Default)]
    struct Reference(BinaryHeap<Reverse<(u32, u32)>>);
    impl Reference {
        fn push(&mut self, key: f32, v: u32) {
            self.0.push(Reverse((bits(key), v)));
        }
        fn least(&self) -> Option<f32> {
            self.0.peek().map(|r| f32::from_bits(r.0.0))
        }
        /// Take out the entry with `key` and payload `v`, which must be there.
        fn take(&mut self, key: f32, v: u32) {
            let want = (bits(key), v);
            let mut held: Vec<_> = std::mem::take(&mut self.0).into_vec();
            let i = held.iter().position(|r| r.0 == want).expect("an entry the queue never held");
            held.swap_remove(i);
            self.0 = held.into();
        }
    }

    fn key_of(r: &mut Rng) -> f32 {
        match r.next() % 101 {
            0 => f32::INFINITY,
            1 => -0.0,
            2 => 0.0,
            _ => (r.next() % 500) as f32 * 0.25,
        }
    }

    #[test]
    fn least8_takes_the_first_least() {
        assert_eq!(least8(&[3.0, 1.0, 2.0, 1.0, 5.0, 1.0, 9.0, 8.0]), (1, 1.0));
        assert_eq!(least8(&[f32::INFINITY; 8]), (0, f32::INFINITY));
        for i in 0..8 {
            let mut k = [7.0; 8];
            k[i] = 6.0;
            assert_eq!(least8(&k), (i, 6.0));
        }
    }

    #[test]
    fn oct_matches_a_reference_heap() {
        for seed in 1..6u64 {
            let mut r = Rng(seed);
            let mut heap = Oct::new();
            let mut reference = Reference::default();
            for round in 0..20_000u32 {
                // Pushes outnumber pops, with many equal keys and a few infinite.
                if !r.next().is_multiple_of(3) || reference.0.is_empty() {
                    let key = key_of(&mut r);
                    heap.push(key, round);
                    reference.push(key, round);
                } else {
                    let least = reference.least().unwrap();
                    assert_eq!(heap.peek_key(), Some(least));
                    let (key, v) = heap.pop().unwrap();
                    assert_eq!(key, least);
                    reference.take(key, v);
                }
                assert_eq!(heap.len(), reference.0.len());
            }
            while let Some(least) = reference.least() {
                let (key, v) = heap.pop().unwrap();
                assert_eq!(key, least);
                reference.take(key, v);
            }
            assert!(heap.pop().is_none() && heap.peek_key().is_none() && heap.is_empty());
        }
    }

    #[test]
    fn oct_sorts_every_size_around_a_block() {
        // Sizes either side of each level's blocks filling.
        for n in 0..80usize {
            let mut heap = Oct::new();
            let keys: Vec<f32> = (0..n).map(|i| ((i * 37) % 11) as f32).collect();
            for (i, &k) in keys.iter().enumerate() {
                heap.push(k, i as u32);
            }
            let mut sorted = keys.clone();
            sorted.sort_by(f32::total_cmp);
            let out: Vec<f32> = std::iter::from_fn(|| heap.pop().map(|(k, _)| k)).collect();
            assert_eq!(out, sorted);
        }
    }

    #[test]
    fn oct_takes_infinite_keys_and_signed_zeros() {
        let mut heap = Oct::new();
        for (i, k) in [f32::INFINITY, 0.0, -0.0, f32::INFINITY, 1.0, 0.0].into_iter().enumerate() {
            heap.push(k, i as u32);
        }
        let out: Vec<f32> = std::iter::from_fn(|| heap.pop().map(|(k, _)| k)).collect();
        assert_eq!(out, [0.0, 0.0, 0.0, 1.0, f32::INFINITY, f32::INFINITY]);
        let mut payloads: Vec<u32> = Vec::new();
        for i in 0..20 {
            heap.push(f32::INFINITY, i);
        }
        while let Some((k, v)) = heap.pop() {
            assert_eq!(k, f32::INFINITY);
            payloads.push(v);
        }
        payloads.sort_unstable();
        assert_eq!(payloads, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn oct_rekeys_as_if_pushed_afresh() {
        let mut r = Rng(11);
        let mut heap = Oct::new();
        for i in 0..3000u32 {
            heap.push((r.next() % 1000) as f32, i);
        }
        for _ in 0..500 {
            heap.pop();
        }
        // A new estimate: the key now depends on the payload alone.
        let new_key = |v: u32| ((v * 7919) % 613) as f32;
        let mut want: Vec<(f32, u32)> = Vec::new();
        heap.rekey(|_, v| {
            want.push((new_key(v), v));
            (new_key(v), v)
        });
        want.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut last = f32::NEG_INFINITY;
        let mut got = Vec::new();
        while let Some((k, v)) = heap.pop() {
            assert!(k >= last && k == new_key(v));
            last = k;
            got.push((k, v));
        }
        got.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        want.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        assert_eq!(got, want);
    }

    #[test]
    fn oct_clears_and_shrinks_for_reuse() {
        let mut heap = Oct::new();
        for i in 0..1000u32 {
            heap.push(i as f32, i);
        }
        let held = heap.bytes();
        assert!(held >= 1000 * (4 + 4));
        heap.clear();
        assert!(heap.is_empty() && heap.pop().is_none());
        assert_eq!(heap.bytes(), held, "cleared, the room stays");
        // Stale keys from before the clear must not surface as children.
        for i in 0..10u32 {
            heap.push(5000.0 - i as f32, i);
        }
        let out: Vec<f32> = std::iter::from_fn(|| heap.pop().map(|(k, _)| k)).collect();
        assert_eq!(out, (0..10).rev().map(|i| 5000.0 - i as f32).collect::<Vec<_>>());
        heap.push(1.0, 1);
        heap.shrink_to_fit();
        assert!(heap.bytes() < held);
        assert_eq!(heap.pop(), Some((1.0, 1)));
        heap.shrink_to_fit();
        assert_eq!(heap.bytes(), 0);
        heap.push(2.0, 2);
        assert_eq!(heap.pop(), Some((2.0, 2)));
        heap.reserve(100);
        assert!(heap.bytes() >= 100 * 8);
    }

    #[test]
    fn oct_keeps_a_dijkstra_order() {
        // Each push at least the last key taken, with runs of equal keys.
        let mut r = Rng(5);
        let mut heap = Oct::new();
        let mut reference = Reference::default();
        let mut floor = 0.0f32;
        for round in 0..30_000u32 {
            if r.next().is_multiple_of(2) || reference.0.is_empty() {
                let step = match r.next() % 10 {
                    0..=2 => 0.0,
                    3 => f32::INFINITY,
                    _ => (r.next() % 300) as f32 * 0.1,
                };
                heap.push(floor + step, round);
                reference.push(floor + step, round);
            } else {
                let (key, v) = heap.pop().unwrap();
                assert_eq!(Some(key), reference.least());
                assert!(key >= floor);
                floor = key;
                reference.take(key, v);
            }
        }
    }
}
