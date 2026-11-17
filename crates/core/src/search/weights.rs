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
