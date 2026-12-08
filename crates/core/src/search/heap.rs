//! The search's queue: a 4-ary min-heap on each entry's key. Half a binary
//! heap's depth, and a node's four children sit side by side, so a pop
//! reads fewer lines of memory. Entries with equal keys come out in an
//! order of the heap's own, not `std`'s `BinaryHeap`'s.

/// An entry's key: never NaN.
pub(crate) trait Keyed: Copy {
    fn key(&self) -> f32;
}

pub(crate) struct Quad<T> {
    items: Vec<T>,
}

impl<T> Default for Quad<T> {
    fn default() -> Self {
        Quad { items: Vec::new() }
    }
}

impl<T: Keyed> Quad<T> {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }
    #[cfg(test)]
    pub(crate) fn reserve(&mut self, more: usize) {
        self.items.reserve(more);
    }
    pub(crate) fn shrink_to_fit(&mut self) {
        self.items.shrink_to_fit();
    }
    pub(crate) fn peek(&self) -> Option<&T> {
        self.items.first()
    }
    #[inline]
    pub(crate) fn push(&mut self, item: T) {
        let key = item.key();
        let mut at = self.items.len();
        self.items.push(item);
        while at > 0 {
            let parent = (at - 1) / 4;
            if self.items[parent].key() <= key {
                break;
            }
            self.items[at] = self.items[parent];
            at = parent;
        }
        self.items[at] = item;
    }
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<T> {
        let last = self.items.pop()?;
        let n = self.items.len();
        if n == 0 {
            return Some(last);
        }
        let top = self.items[0];
        let key = last.key();
        let mut at = 0;
        loop {
            let first = 4 * at + 1;
            if first >= n {
                break;
            }
            let mut least = first;
            let mut least_key = self.items[first].key();
            for (i, child) in self.items[first + 1..(first + 4).min(n)].iter().enumerate() {
                let k = child.key();
                if k < least_key {
                    least = first + 1 + i;
                    least_key = k;
                }
            }
            if key <= least_key {
                break;
            }
            self.items[at] = self.items[least];
            at = least;
        }
        self.items[at] = last;
        Some(top)
    }
    /// Every entry replaced by `f` of it, keys and all, in heap order again.
    pub(crate) fn rekey(&mut self, mut f: impl FnMut(T) -> T) {
        let items = std::mem::take(&mut self.items);
        self.items.reserve(items.len());
        for item in items {
            self.push(f(item));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Keyed for (f32, u32) {
        fn key(&self) -> f32 {
            self.0
        }
    }

    #[test]
    fn entries_come_out_least_key_first() {
        let mut state = 7u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 40) as u32
        };
        let mut heap = Quad::new();
        let mut held: Vec<f32> = Vec::new();
        for round in 0..20_000u32 {
            // Pushes outnumber pops, with many equal keys and a few infinite.
            if next() % 3 != 0 || held.is_empty() {
                let key = if next() % 97 == 0 { f32::INFINITY } else { (next() % 500) as f32 * 0.25 };
                heap.push((key, round));
                held.push(key);
            } else {
                let least = held.iter().copied().fold(f32::INFINITY, f32::min);
                assert_eq!(heap.peek().unwrap().0, least);
                assert_eq!(heap.pop().unwrap().0, least);
                held.swap_remove(held.iter().position(|&k| k == least).unwrap());
            }
        }
        held.sort_by(f32::total_cmp);
        for key in held {
            assert_eq!(heap.pop().unwrap().0, key);
        }
        assert!(heap.pop().is_none() && heap.peek().is_none());
    }
}
