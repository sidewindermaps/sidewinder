//! A small memo for one point search. Collisions recompute; each search
//! takes a new stamp, so nothing one search kept answers another's.
use std::cell::Cell;

// 768 KiB a workspace that has run a lazy point search, independent of graph
// size, kept with the pooled `Search` and reused rather than allocated,
// filled and freed per search. Smaller tables lose most long-trip weight reuse.
const SLOTS: usize = 65_536;

// The callback (including avoid/corridor/loop additions) is fixed for this
// invocation. Store its final bits, not base weights that could cross views.
// Cell allows the A* heuristic and relax closures to borrow the same memo.
/// A direction, the stamp of the search that stored it, and its final weight bits.
type Slot = Cell<(u32, u32, f32)>;

/// The point search's slots, kept with its workspace between searches.
#[derive(Default)]
pub(super) struct Memo {
    slots: Vec<Slot>,
    stamp: u32,
}

impl Memo {
    /// A new search: nothing kept answers it. O(1) but once in 2^32 searches.
    pub(super) fn begin(&mut self) {
        if self.slots.is_empty() {
            // Stamp 0 is never a search's.
            self.slots = vec![Cell::new((crate::graph::NONE, 0, 0.0)); SLOTS];
        }
        if self.stamp == u32::MAX {
            self.slots.iter_mut().for_each(|s| s.get_mut().1 = 0);
            self.stamp = 0;
        }
        self.stamp += 1;
    }
    pub(super) fn bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<Slot>()
    }
    pub(super) fn release(&mut self) {
        self.slots = Vec::new();
    }
}

pub(super) struct Weights<'a, F> {
    compute: F,
    memo: Option<(&'a [Slot], u32)>,
}
impl<'a, F: Fn(u32) -> f32> Weights<'a, F> {
    /// `memo` must have `begun` this search, unless `cached`.
    pub(super) fn new(cached: bool, compute: F, memo: &'a Memo) -> Self {
        Self {
            compute,
            memo: (!cached).then_some((&memo.slots[..], memo.stamp)),
        }
    }
    #[inline]
    pub(super) fn get(&self, de: u32) -> f32 {
        let Some((slots, stamp)) = self.memo else { return (self.compute)(de) };
        let slot = &slots[de as usize & (SLOTS - 1)];
        let (key, at, weight) = slot.get();
        if key == de && at == stamp {
            return weight;
        }
        let weight = (self.compute)(de);
        slot.set((de, stamp, weight));
        weight
    }
}

/// A tree's memo of each direction's weight and seconds, kept with the
/// tree's own state: arrivals at a junction ask for the same streets, and
/// a tree wants the time of every street it takes. Direct-mapped as the
/// point search's is; a collision recomputes. One search's entries never
/// answer another's: each search takes a new stamp.
#[derive(Default)]
pub(super) struct Pairs {
    /// (direction, stamp, weight, seconds).
    slots: Vec<(u32, u32, f32, f32)>,
    stamp: u32,
}

// 512 KiB a tree that has searched, released with the tree's state.
const PAIR_SLOTS: usize = 32_768;

impl Pairs {
    /// A new search: nothing kept answers it.
    pub(super) fn begin(&mut self) {
        if self.stamp == u32::MAX {
            self.slots.iter_mut().for_each(|s| s.1 = 0);
            self.stamp = 0;
        }
        self.stamp += 1;
    }
    #[inline]
    pub(super) fn get(&mut self, m: &crate::cost::Metric, de: u32) -> (f32, f32) {
        if self.slots.is_empty() {
            // Stamp 0 is never a search's.
            self.slots = vec![(crate::graph::NONE, 0, 0.0, 0.0); PAIR_SLOTS];
        }
        let slot = &mut self.slots[de as usize & (PAIR_SLOTS - 1)];
        if slot.0 == de && slot.1 == self.stamp {
            return (slot.2, slot.3);
        }
        let (weight, seconds) = m.weight_and_seconds(de);
        *slot = (de, self.stamp, weight, seconds);
        (weight, seconds)
    }
    pub(super) fn bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<(u32, u32, f32, f32)>()
    }
    pub(super) fn release(&mut self) {
        self.slots = Vec::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_recompute_and_preserve_every_float_bit() {
        let calls = Cell::new(0);
        let bits = [0, 0x8000_0000, 0x7f80_0000, 0xff80_0000, 0x7fc0_0042, 123.25f32.to_bits()];
        let mut kept = Memo::default();
        kept.begin();
        let memo = Weights::new(
            false,
            |de| {
                calls.set(calls.get() + 1);
                f32::from_bits(bits[de as usize % bits.len()])
            },
            &kept,
        );
        for de in 0..bits.len() as u32 {
            for key in [de, de, de + SLOTS as u32, de + SLOTS as u32, de] {
                assert_eq!(memo.get(key).to_bits(), bits[key as usize % bits.len()]);
            }
        }
        assert_eq!(calls.get(), bits.len() * 3);
        assert_eq!(kept.bytes(), 768 * 1024);
    }

    #[test]
    fn cached_weights_read_nothing_and_each_search_starts_empty() {
        let calls = Cell::new(0);
        let compute = |de| {
            calls.set(calls.get() + 1);
            de as f32
        };
        let mut kept = Memo::default();
        let cached = Weights::new(true, compute, &kept);
        assert!(cached.memo.is_none() && kept.bytes() == 0);
        cached.get(1);
        cached.get(1);
        assert_eq!(calls.get(), 2);
        for _ in 0..2 {
            kept.begin();
            let memo = Weights::new(false, compute, &kept);
            memo.get(1);
            memo.get(1);
        }
        assert_eq!(calls.get(), 4);
        // Another search's weight for the same direction is never returned,
        // even after the stamp wraps.
        kept.begin();
        Weights::new(false, |_| 1.0, &kept).get(5);
        kept.stamp = u32::MAX;
        kept.begin();
        assert_eq!(Weights::new(false, |_| 2.0, &kept).get(5), 2.0);
        kept.begin();
        assert_eq!(Weights::new(false, |_| 3.0, &kept).get(5), 3.0);
        kept.release();
        assert_eq!(kept.bytes(), 0);
    }
}
