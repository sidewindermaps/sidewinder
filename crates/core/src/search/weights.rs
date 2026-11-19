//! A small, disposable memo for one point search. Collisions recompute;
//! nothing survives the search or occupies memory for an idle region.
use std::cell::Cell;

// 512 KiB per active lazy point search, independent of graph size. At the
// live service's 12 permits this is 6 MiB, with no region/model retention.
// Smaller tables lose most long-trip reuse; see local benchmarks (#70).
const SLOTS: usize = 65_536;

// The callback (including avoid/corridor/loop additions) is fixed for this
// invocation. Store its final bits, not base weights that could cross views.
// Cell allows the A* heuristic and relax closures to borrow the same memo;
// this value is local, never put in the shared Metric or pooled Search.
/// A direction's tag and its final weight bits.
type Slot = Cell<(u32, f32)>;

pub(super) struct Weights<F> {
    compute: F,
    slots: Option<Box<[Slot]>>,
}
impl<F: Fn(u32) -> f32> Weights<F> {
    pub(super) fn new(cached: bool, compute: F) -> Self {
        Self {
            compute,
            // NONE is never a physical direction. It is only the empty tag.
            slots: (!cached).then(|| vec![Cell::new((crate::graph::NONE, 0.0)); SLOTS].into_boxed_slice()),
        }
    }
    #[inline]
    pub(super) fn get(&self, de: u32) -> f32 {
        let Some(slots) = &self.slots else { return (self.compute)(de) };
        let slot = &slots[de as usize & (SLOTS - 1)];
        let (key, weight) = slot.get();
        if key == de {
            return weight;
        }
        let weight = (self.compute)(de);
        slot.set((de, weight));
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
        let memo = Weights::new(false, |de| {
            calls.set(calls.get() + 1);
            f32::from_bits(bits[de as usize % bits.len()])
        });
        for de in 0..bits.len() as u32 {
            for key in [de, de, de + SLOTS as u32, de + SLOTS as u32, de] {
                assert_eq!(memo.get(key).to_bits(), bits[key as usize % bits.len()]);
            }
        }
        assert_eq!(calls.get(), bits.len() * 3);
        assert_eq!(memo.slots.unwrap().len() * std::mem::size_of::<Slot>(), 512 * 1024);
    }

    #[test]
    fn cached_weights_allocate_nothing_and_each_search_starts_empty() {
        let calls = Cell::new(0);
        let compute = |de| {
            calls.set(calls.get() + 1);
            de as f32
        };
        let cached = Weights::new(true, compute);
        assert!(cached.slots.is_none());
        cached.get(1);
        cached.get(1);
        assert_eq!(calls.get(), 2);
        for _ in 0..2 {
            let memo = Weights::new(false, compute);
            memo.get(1);
            memo.get(1);
        }
        assert_eq!(calls.get(), 4);
    }
}
