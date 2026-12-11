//! A bounded cache of lazy metrics' base weights (#274), shared by every
//! metric given the same pool: what `Metric::compute` worked out for a
//! direction, kept so the next search asks for it without working it out.
//!
//! A direction's base `(weight, seconds)` packs into one `AtomicU64`, read
//! and written whole, so no reader sees half of one. Directions are kept in
//! pages of `PAGE` (32 KiB): the graph is Hilbert-ordered, so a city's
//! streets fill a few hundred of them. A pool holds at most its budget's
//! pages, and past it forgets the least recently asked for (a clock).
//!
//! A search asks for a direction through its thread's own small table of the
//! pages it read last, without a lock or an atomic read-modify-write; only a
//! page the thread hasn't got takes the pool's lock. A page the pool forgets
//! lives on only while a thread still holds it; each thread periodically lets
//! go of its table after `EVICT_SWEEP` evictions in a shard (or when a metric
//! is dropped) so forgotten pages are reclaimed without wiping every worker's
//! table on every eviction.
//!
//! Only the base is kept, never a request's overlay or private-street view:
//! those apply on top of it (`Metric::weight`), so a kept weight is the bit
//! the metric would work out again.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Directions in a page: 4096, 32 KiB of packed weights.
pub const PAGE_SHIFT: u32 = 12;
const PAGE: usize = 1 << PAGE_SHIFT;
pub const PAGE_BYTES: usize = PAGE * std::mem::size_of::<u64>();

/// A pool's budget when none is given, MiB.
pub const DEFAULT_MB: usize = 384;

/// A slot not yet worked out: two NaNs' bits, which no weight or time is
/// stored as (a computed pair with exactly these bits is never kept).
const EMPTY: u64 = u64::MAX;

/// Pages each thread keeps at hand.
const LOCAL_SLOTS: usize = 128;

/// The pool's shards at most, each with its own lock and share of the budget.
const SHARDS: usize = 16;

/// Evictions per shard before nudging threads to drop stale local handles.
/// Avoids wiping every worker's local table on every eviction once the pool
/// is full; lingering handles are still bounded to `LOCAL_SLOTS` per thread.
const EVICT_SWEEP: usize = 256;

type Page = [AtomicU64];

/// Every metric's id is different, across pools too (0 is none's).
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Pages forgotten so far, by any pool: a thread that sees it move lets go
/// of the pages it holds.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

/// Kept weights, up to a byte budget, for any number of metrics.
pub struct WeightPool {
    shards: Box<[Mutex<Shard>]>,
}

/// A share of the pool's pages, forgotten in clock order.
struct Shard {
    cap: usize,
    index: HashMap<(u64, u32), usize>,
    frames: Vec<Frame>,
    hand: usize,
    evicts: usize,
}

struct Frame {
    key: (u64, u32),
    page: Arc<Page>,
    used: bool,
}

impl WeightPool {
    /// A pool of up to `mb` MiB of weights; None for 0 (keep nothing).
    pub fn with_mb(mb: usize) -> Option<Arc<WeightPool>> {
        Self::with_pages(mb.saturating_mul(1 << 20) / PAGE_BYTES)
    }

    /// A pool of up to `pages` pages; None for 0. Nothing is allocated
    /// until a page is asked for.
    pub fn with_pages(pages: usize) -> Option<Arc<WeightPool>> {
        if pages == 0 {
            return None;
        }
        let n = pages.min(SHARDS);
        let shards = (0..n)
            .map(|i| {
                Mutex::new(Shard {
                    cap: pages / n + usize::from(i < pages % n),
                    index: HashMap::new(),
                    frames: Vec::new(),
                    hand: 0,
                    evicts: 0,
                })
            })
            .collect();
        Some(Arc::new(WeightPool { shards }))
    }

    /// The most pages the pool keeps.
    pub fn capacity(&self) -> usize {
        self.shards.iter().map(|s| lock(s).cap).sum()
    }

    /// The pages it keeps now.
    pub fn pages(&self) -> usize {
        self.shards.iter().map(|s| lock(s).frames.len()).sum()
    }

    /// A metric's pages go round the shards in turn, so a city's share them evenly.
    fn shard(&self, key: (u64, u32)) -> &Mutex<Shard> {
        let start = key.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
        &self.shards[(start + u64::from(key.1)) as usize % self.shards.len()]
    }

    /// The page for `key`, made if the pool hasn't got it, forgetting
    /// another past the budget.
    fn page(&self, key: (u64, u32)) -> Arc<Page> {
        let shard = self.shard(key);
        {
            let mut s = lock(shard);
            if let Some(&i) = s.index.get(&key) {
                let f = &mut s.frames[i];
                f.used = true;
                return f.page.clone();
            }
        }
        // Allocate and initialise the 32 KiB page outside the shard lock.
        let page: Arc<Page> = (0..PAGE).map(|_| AtomicU64::new(EMPTY)).collect();
        let mut s = lock(shard);
        if let Some(&i) = s.index.get(&key) {
            let f = &mut s.frames[i];
            f.used = true;
            return f.page.clone();
        }
        let frame = Frame {
            key,
            page: page.clone(),
            used: false,
        };
        let at = if s.frames.len() < s.cap {
            s.frames.push(frame);
            s.frames.len() - 1
        } else {
            // The clock: pass over (and clear) pages asked for since the
            // hand last came by, forget the first that wasn't.
            let n = s.frames.len();
            let mut i = s.hand % n;
            while std::mem::take(&mut s.frames[i].used) {
                i = (i + 1) % n;
            }
            let old = std::mem::replace(&mut s.frames[i], frame);
            s.index.remove(&old.key);
            s.hand = i + 1;
            s.evicts += 1;
            if s.evicts.is_multiple_of(EVICT_SWEEP) {
                FORGOTTEN.fetch_add(1, Relaxed);
            }
            i
        };
        s.index.insert(key, at);
        page
    }

    /// Forget every page of a metric that's gone.
    fn release(&self, id: u64) {
        let mut any = false;
        for s in self.shards.iter() {
            let mut s = lock(s);
            if s.index.keys().all(|k| k.0 != id) {
                continue;
            }
            any = true;
            s.frames.retain(|f| f.key.0 != id);
            let s = &mut *s;
            s.index = s.frames.iter().enumerate().map(|(i, f)| (f.key, i)).collect();
            s.hand = 0;
        }
        if any {
            FORGOTTEN.fetch_add(1, Relaxed);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One metric's place in a pool: its clones (overlays, private-street views)
/// share it, and its pages are forgotten when the last of them goes.
#[derive(Clone)]
pub struct PagedWeights {
    owner: Arc<Owner>,
}

struct Owner {
    pool: Arc<WeightPool>,
    id: u64,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.pool.release(self.id);
    }
}

/// Direct-mapped slots in each `PageReader` (1024 pages = 4M directions,
/// 24 KiB total). Holds an entire regional isochrone's Hilbert pages with a
/// single tag comparison per direction and near-zero conflict misses.
const READER_SLOTS: usize = 1024;

impl PagedWeights {
    pub fn new(pool: &Arc<WeightPool>) -> PagedWeights {
        PagedWeights {
            owner: Arc::new(Owner {
                pool: pool.clone(),
                id: NEXT_ID.fetch_add(1, Relaxed),
            }),
        }
    }

    /// A search-local reader over this metric's pool pages: direct-mapped with
    /// no TLS lookup, RefCell borrow, or eviction sweep per direction. Dropped
    /// when the search ends, releasing all held pages.
    pub fn reader(&self) -> PageReader<'_> {
        PageReader {
            paged: self,
            forgotten_seen: FORGOTTEN.load(Relaxed),
            slots: vec![ReaderSlot::EMPTY; READER_SLOTS].into_boxed_slice(),
        }
    }

    /// A direction's base `(weight, seconds)`: kept, or worked out by
    /// `compute` and kept. Bit for bit what `compute` gives.
    #[inline]
    pub fn get_or(&self, de: u32, compute: impl FnOnce() -> (f32, f32)) -> (f32, f32) {
        let key = (self.owner.id, de >> PAGE_SHIFT);
        let off = de as usize & (PAGE - 1);
        let found = LOCAL.try_with(|l| {
            // Taken already only if `compute` came back here; it doesn't,
            // but a miss is always right.
            let mut l = l.try_borrow_mut().ok()?;
            let page = l.page(&self.owner.pool, key);
            let bits = page[off].load(Relaxed);
            Some(if bits == EMPTY { Err(page.clone()) } else { Ok(unpack(bits)) })
        });
        match found {
            Ok(Some(Ok(pair))) => pair,
            Ok(Some(Err(page))) => {
                let pair = compute();
                let bits = pack(pair);
                // Threads that both work it out store the same bits.
                if bits != EMPTY {
                    page[off].store(bits, Relaxed);
                }
                pair
            }
            // The thread is exiting, or the table is in use.
            _ => compute(),
        }
    }
}

#[derive(Clone)]
struct ReaderSlot {
    id: u32,
    page: Option<Arc<Page>>,
}

impl ReaderSlot {
    const EMPTY: Self = Self { id: u32::MAX, page: None };
}

/// A single search's direct-mapped handle cache over one metric's `PagedWeights`.
pub struct PageReader<'a> {
    paged: &'a PagedWeights,
    forgotten_seen: u64,
    slots: Box<[ReaderSlot]>,
}

impl PageReader<'_> {
    /// A direction's base `(weight, seconds)`: read from a cached page handle,
    /// or loaded from the pool / computed on miss. Bit-for-bit identical to
    /// `PagedWeights::get_or`.
    #[inline(always)]
    pub fn get_or(&mut self, de: u32, compute: impl FnOnce() -> (f32, f32)) -> (f32, f32) {
        let p = de >> PAGE_SHIFT;
        let idx = p as usize & (READER_SLOTS - 1);
        let slot = &self.slots[idx];
        let page: &Page = if slot.id == p { slot.page.as_deref().unwrap() } else { self.load(idx, p) };
        let bits = page[de as usize & (PAGE - 1)].load(Relaxed);
        if bits != EMPTY { unpack(bits) } else { self.fill(idx, de, compute) }
    }

    #[cold]
    #[inline(never)]
    fn load(&mut self, idx: usize, p: u32) -> &Page {
        let page = self.paged.owner.pool.page((self.paged.owner.id, p));
        let now = FORGOTTEN.load(Relaxed);
        if now != self.forgotten_seen {
            self.forgotten_seen = now;
            self.slots.fill(ReaderSlot::EMPTY);
        }
        let slot = &mut self.slots[idx];
        slot.id = p;
        slot.page.insert(page)
    }

    #[cold]
    #[inline(never)]
    fn fill(&mut self, idx: usize, de: u32, compute: impl FnOnce() -> (f32, f32)) -> (f32, f32) {
        let pair = compute();
        let bits = pack(pair);
        if bits != EMPTY
            && let Some(page) = &self.slots[idx].page
        {
            page[de as usize & (PAGE - 1)].store(bits, Relaxed);
        }
        pair
    }
}

#[inline]
fn pack((w, s): (f32, f32)) -> u64 {
    u64::from(w.to_bits()) | (u64::from(s.to_bits()) << 32)
}

#[inline]
fn unpack(bits: u64) -> (f32, f32) {
    (f32::from_bits(bits as u32), f32::from_bits((bits >> 32) as u32))
}

/// A thread's pages at hand, by (metric, page): direct-mapped.
struct Local {
    /// `FORGOTTEN` when the table was last emptied.
    seen: u64,
    slots: Box<[Slot]>,
}

#[derive(Default)]
struct Slot {
    key: (u64, u32),
    page: Option<Arc<Page>>,
}

thread_local! {
    static LOCAL: RefCell<Local> = RefCell::new(Local {
        seen: FORGOTTEN.load(Relaxed),
        slots: (0..LOCAL_SLOTS).map(|_| Slot::default()).collect(),
    });
}

impl Local {
    #[inline]
    fn page(&mut self, pool: &WeightPool, key: (u64, u32)) -> &Arc<Page> {
        let now = FORGOTTEN.load(Relaxed);
        if now != self.seen {
            // A pool forgot a page: let go of everything, so none outlives it here.
            self.seen = now;
            self.slots.iter_mut().for_each(|s| s.page = None);
        }
        let i = (key.1 as usize ^ (key.0 as usize).wrapping_mul(0x9E37_79B9)) & (LOCAL_SLOTS - 1);
        let slot = &mut self.slots[i];
        if slot.key != key || slot.page.is_none() {
            slot.page = Some(pool.page(key));
            slot.key = key;
        }
        slot.page.as_ref().expect("just filled")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pure(id: u64, de: u32) -> (f32, f32) {
        let x = (de as f32) * 0.5 + id as f32;
        if de.is_multiple_of(7) {
            (f32::INFINITY, x)
        } else {
            (x, if de.is_multiple_of(11) { f32::INFINITY } else { x * 2.0 })
        }
    }

    #[test]
    fn packs_every_bit() {
        for pair in [
            (0.0, 0.0),
            (-0.0, 1.5),
            (f32::INFINITY, 3.0),
            (2.0, f32::INFINITY),
            (f32::MIN_POSITIVE, f32::MAX),
        ] {
            let back = unpack(pack(pair));
            assert_eq!((back.0.to_bits(), back.1.to_bits()), (pair.0.to_bits(), pair.1.to_bits()));
        }
        assert_ne!(pack((f32::NAN, f32::NAN)), EMPTY, "a computed NaN isn't mistaken for an empty slot");
    }

    #[test]
    fn zero_budget_keeps_nothing() {
        assert!(WeightPool::with_mb(0).is_none());
        assert!(WeightPool::with_pages(0).is_none());
        assert_eq!(WeightPool::with_mb(DEFAULT_MB).unwrap().capacity(), DEFAULT_MB * (1 << 20) / PAGE_BYTES);
    }

    #[test]
    fn works_each_direction_out_once() {
        let pool = WeightPool::with_pages(8).unwrap();
        let w = PagedWeights::new(&pool);
        let calls = std::cell::Cell::new(0);
        for _ in 0..3 {
            for de in 0..3 * PAGE as u32 {
                let got = w.get_or(de, || {
                    calls.set(calls.get() + 1);
                    pure(0, de)
                });
                assert_eq!(pack(got), pack(pure(0, de)));
            }
        }
        assert_eq!(calls.get(), 3 * PAGE);
        assert_eq!(pool.pages(), 3);
    }

    #[test]
    fn forgets_past_its_budget_and_a_dropped_metrics_pages() {
        let pool = WeightPool::with_pages(3).unwrap();
        let a = PagedWeights::new(&pool);
        let b = PagedWeights::new(&pool);
        for de in (0..20 * PAGE as u32).step_by(97) {
            assert_eq!(pack(a.get_or(de, || pure(1, de))), pack(pure(1, de)));
            assert_eq!(pack(b.get_or(de, || pure(2, de))), pack(pure(2, de)));
            assert!(pool.pages() <= 3);
        }
        drop(a);
        let left = pool.pages();
        drop(b);
        assert!(left <= 3);
        assert_eq!(pool.pages(), 0);
    }

    #[test]
    fn threads_share_a_tiny_pool_exactly() {
        let pool = WeightPool::with_pages(4).unwrap();
        let metrics: Vec<(u64, PagedWeights)> = (0..3).map(|i| (i, PagedWeights::new(&pool))).collect();
        std::thread::scope(|s| {
            for t in 0..8u32 {
                let (metrics, pool) = (&metrics, &pool);
                s.spawn(move || {
                    for round in 0..4u32 {
                        for de in (t * 13..40 * PAGE as u32).step_by(211 + round as usize) {
                            for (id, w) in metrics {
                                assert_eq!(pack(w.get_or(de, || pure(*id, de))), pack(pure(*id, de)));
                            }
                            assert!(pool.pages() <= 4);
                        }
                    }
                });
            }
        });
        assert!(pool.pages() <= 4);
    }

    #[test]
    fn page_reader_matches_get_or_across_slot_evictions_and_threads() {
        let pool = WeightPool::with_pages(32).unwrap();
        let w = PagedWeights::new(&pool);
        // Touch pages spaced by READER_SLOTS so direct-mapped slots collide and replace.
        let colliding: Vec<u32> = [0u32, 1, READER_SLOTS as u32, READER_SLOTS as u32 + 1, 2 * READER_SLOTS as u32]
            .into_iter()
            .flat_map(|p| [p * PAGE as u32, p * PAGE as u32 + 7, p * PAGE as u32 + PAGE as u32 - 1])
            .collect();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let w = &w;
                    let colliding = &colliding;
                    s.spawn(move || {
                        let mut reader = w.reader();
                        for _ in 0..3 {
                            for &de in colliding {
                                let a = reader.get_or(de, || pure(7, de));
                                let b = w.get_or(de, || pure(7, de));
                                assert_eq!(pack(a), pack(b));
                                assert_eq!(pack(a), pack(pure(7, de)));
                            }
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
        });
    }

    #[test]
    fn page_reader_drops_evicted_pages_when_forgotten_advances() {
        let pool = WeightPool::with_pages(2).unwrap();
        let w = PagedWeights::new(&pool);
        let mut reader = w.reader();

        // Populate two distinct pages in `reader`.
        let _ = reader.get_or(0, || pure(1, 0));
        let _ = reader.get_or(PAGE as u32, || pure(1, PAGE as u32));
        let weak0 = Arc::downgrade(reader.slots[0].page.as_ref().unwrap());
        let weak1 = Arc::downgrade(reader.slots[1].page.as_ref().unwrap());

        // Evict `w`'s pages from the 2-page pool via another metric, then drop it to
        // guarantee `FORGOTTEN` advances.
        let other = PagedWeights::new(&pool);
        for p in 0..8u32 {
            let de = p * PAGE as u32;
            let _ = other.get_or(de, || pure(2, de));
        }
        drop(other);

        // Before `reader` misses again, only `reader` itself still pins pages 0 and 1.
        assert_eq!(weak0.strong_count(), 1);
        assert_eq!(weak1.strong_count(), 1);

        // Next miss enters `load()`, observes `FORGOTTEN` advanced, and clears old slots.
        let de2 = 2 * PAGE as u32;
        assert_eq!(pack(reader.get_or(de2, || pure(1, de2))), pack(pure(1, de2)));
        assert_eq!(weak0.strong_count(), 0, "evicted page 0 remained pinned");
        assert_eq!(weak1.strong_count(), 0, "evicted page 1 remained pinned");
        assert_eq!(reader.slots.iter().filter(|s| s.page.is_some()).count(), 1);

        // Subsequent reads reload cleanly with exact values.
        assert_eq!(pack(reader.get_or(0, || pure(1, 0))), pack(pure(1, 0)));
    }
}
