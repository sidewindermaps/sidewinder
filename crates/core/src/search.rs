//! Finding a route: A* over directions of stretches, so a turn can cost
//! something, from a point on one stretch to a point on another.
//!
//! The estimate is the straight-line distance to the finish times the least a
//! metre can cost, so it never overestimates and the route found is the
//! cheapest.
//!
//! Search state lives in pages of 4,096 directions, allocated only where a
//! search goes and reset by a stamp per page. Stretches are numbered along a
//! Hilbert curve, so a city trip touches few pages: a search costs memory for
//! the area it explores, not for the whole graph. Lazy point searches also
//! use a disposable 512 KiB weight memo, independent of the map's size.

use crate::cost::{INF, Metric};
use crate::geo::{haversine, line_at_most};
use crate::graph::{Graph, NONE};
use heap::Oct;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
};

mod heap;
mod isochrone;
pub mod potential;
pub mod potential_tt;
pub use isochrone::{CapCheck, Earliest, Fastest, Sampled, Sampling, Timed, TimedHints};
#[cfg(feature = "lazy-profile")]
pub mod lazy_profile;
pub mod sides;
mod stages;
mod weights;
use stages::{Labels, Plain, StagedLabels};
pub(crate) use stages::{Machine, Stage};

#[derive(Clone, Copy, Debug)]
pub struct Snap {
    pub edge: u32,
    /// How far along the edge from `edge_from`, as a share of its length.
    pub frac: f64,
    pub point: [f64; 2],
    /// The segment of the edge's line the point is on.
    pub seg: u32,
    pub dist_m: f32,
    /// Original query point; None means the centreline (either side within 2 m).
    pub original: Option<[f64; 2]>,
    /// Optional heading restriction: `Some(0)` allows only `edge * 2` (forward),
    /// `Some(1)` only `edge * 2 + 1` (backward), and `None` allows either direction.
    pub dir: Option<u8>,
}

impl Snap {
    /// Whether this snap permits starting or finishing on directed edge `de`.
    #[inline]
    pub fn allows(&self, de: u32) -> bool {
        self.dir.is_none_or(|d| (de & 1) as u8 == d)
    }
}

/// How many directions one search may settle before giving up. Missouri's
/// longest 90-mile trips settle 1.7M, Los Angeles to Oceanside (75 miles crow-fly) 5.8M.
pub const MAX_SETTLED: usize = 8_000_000;

/// Roundoff allowance on the whole lower bound, before weighted A* inflates
/// it. Ten parts per million is well above the relative error in the few f32
/// products, divisions and conversions used by straight-line and potential bounds.
/// Potential customization must accumulate in f64: long f32 sums can exceed this
/// allowance, and the tables' one-unit quantization allowance cannot cover them.
pub const LOWER_BOUND_SCALE: f32 = 1.0 - 1e-5;

/// Keep a snap's share (and its complement near an endpoint) in f64 through
/// the multiplication, then round to the search's f32 cost, length or time.
pub(crate) fn portion(value: f32, share: f64) -> f32 {
    (f64::from(value) * share) as f32
}

/// The cutoff a leg's potential is bounded by, as `(scale, extra)`
/// on the start's own potential: None for the whole of it. Any cutoff
/// leaves the route as it was (the search widens before a cut-off estimate
/// could be popped); this one is wide enough that it seldom has to, and
/// wider where the potential is a looser bound. A leg past pass-by points
/// takes its stages' bounds from the estimate before searching, and a
/// potential divided by more than 4 bounds too loosely to cut off.
fn potential_margin(e: &crate::hierarchy::customize::Estimate, staged: bool) -> Option<(f32, f32)> {
    if staged || e.divide > 4.0 {
        return None;
    }
    Some((2.0 * e.divide, 600.0 * e.divide))
}

/// MAX_SETTLED, or SIDEWINDER_MAX_SETTLED from the environment (for tests).
fn max_settled() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| crate::env::var("MAX_SETTLED").ok().and_then(|v| v.parse().ok()).unwrap_or(MAX_SETTLED))
}

/// Actual settled work shared by every search in a request, including failures.
/// Core planners may be reused across requests, so their default is unlimited;
/// the server explicitly installs a fresh request budget.
pub struct WorkBudget {
    limit: usize,
    used: AtomicUsize,
    legs: AtomicUsize,
    total: Option<Arc<WorkBudget>>,
}
impl WorkBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
            legs: AtomicUsize::new(0),
            total: None,
        }
    }
    /// Route/loop leg searches begun, including unsuccessful loop attempts.
    pub fn legs(&self) -> usize {
        self.legs.load(AtomicOrdering::Relaxed)
    }
    /// Record `n` leg searches from an isolated child budget after join.
    pub fn add_legs(&self, n: usize) {
        if n > 0 {
            self.legs.fetch_add(n, AtomicOrdering::Relaxed);
        }
    }
    pub fn used(&self) -> usize {
        self.used.load(AtomicOrdering::Relaxed)
    }
    pub fn exhausted(&self) -> bool {
        self.used() >= self.limit
    }
    /// Directions still to be settled before this allowance runs out.
    pub fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used())
    }
    #[inline]
    fn add_ancestors(&self, delta: usize) {
        let mut parent = self.total.as_deref();
        while let Some(total) = parent {
            total.used.fetch_add(delta, AtomicOrdering::Relaxed);
            parent = total.total.as_deref();
        }
    }

    #[inline]
    fn sub_ancestors(&self, delta: usize) {
        let mut parent = self.total.as_deref();
        while let Some(total) = parent {
            total.used.fetch_sub(delta, AtomicOrdering::Relaxed);
            parent = total.total.as_deref();
        }
    }

    /// Charge `n` already-settled directions against this allowance (and any
    /// ancestor totals), capping at `limit` and returning `Err(Exhausted)` if
    /// the allowance could not cover all `n`.
    pub fn charge(&self, n: usize) -> Result<(), SearchStopped> {
        if n == 0 {
            return Ok(());
        }
        let mut used = self.used.load(AtomicOrdering::Relaxed);
        let (charged, exhausted) = loop {
            let rem = self.limit.saturating_sub(used);
            let take = n.min(rem);
            if take == 0 {
                break (0, true);
            }
            match self
                .used
                .compare_exchange_weak(used, used + take, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
            {
                Ok(_) => break (take, take < n),
                Err(actual) => used = actual,
            }
        };
        if charged > 0 {
            self.add_ancestors(charged);
        }
        if exhausted { Err(SearchStopped::Exhausted) } else { Ok(()) }
    }
}

/// Per-search work and request lifetime, shared by point and tree searches.
#[derive(Clone)]
pub struct SearchControl {
    pub max_settled: usize,
    pub cancelled: Arc<AtomicBool>,
    pub work: Arc<WorkBudget>,
    /// Optional per-scope abort signal (e.g. peer failure or speculative
    /// helper) checked alongside `cancelled` without mutating the caller's flag.
    #[doc(hidden)]
    pub abort: Option<Arc<AtomicBool>>,
}
impl Default for SearchControl {
    fn default() -> Self {
        Self {
            max_settled: max_settled(),
            cancelled: Arc::new(AtomicBool::new(false)),
            work: Arc::new(WorkBudget::new(usize::MAX)),
            abort: None,
        }
    }
}
impl SearchControl {
    /// Truly unbounded control (never stops on `max_settled` or `work`), for
    /// internal uncontrolled convenience wrappers.
    pub fn unlimited() -> Self {
        Self {
            max_settled: usize::MAX,
            cancelled: Arc::new(AtomicBool::new(false)),
            abort: None,
            work: Arc::new(WorkBudget::new(usize::MAX)),
        }
    }
    pub fn request() -> Self {
        Self {
            work: Arc::new(WorkBudget::new(64_000_000)),
            ..Self::default()
        }
    }
    /// A fresh leg allowance, retaining cancellation and request work telemetry.
    pub fn for_leg(&self) -> Self {
        self.work.legs.fetch_add(1, AtomicOrdering::Relaxed);
        Self {
            work: Arc::new(WorkBudget {
                limit: self.work.limit,
                used: AtomicUsize::new(0),
                legs: AtomicUsize::new(0),
                total: Some(self.work.clone()),
            }),
            ..self.clone()
        }
    }
    /// One allowance of `limit` settled directions shared by every leg of a
    /// request (a drive's 16 M, `car::REQUEST_WORK`), counted into the
    /// request's own as `for_leg` is. Each search keeps its own `max_settled`.
    pub fn shared(&self, limit: usize) -> Self {
        Self {
            work: Arc::new(WorkBudget {
                limit,
                used: AtomicUsize::new(0),
                legs: AtomicUsize::new(0),
                total: Some(self.work.clone()),
            }),
            ..self.clone()
        }
    }
    /// An allowance of `limit` settled directions of its own beside this
    /// control's, never drawn from it, counted into the request's work as
    /// this one's is: a leg's searches past pass-by points, so the
    /// leg without them always has the whole of its own.
    pub fn beside(&self, limit: usize) -> Self {
        Self {
            work: Arc::new(WorkBudget {
                limit,
                used: AtomicUsize::new(0),
                legs: AtomicUsize::new(0),
                total: self.work.total.clone(),
            }),
            ..self.clone()
        }
    }
    /// The control for a request's next leg: a fresh allowance (`for_leg`),
    /// or a turn of `shared`'s, which its earlier legs have drawn on.
    pub fn leg_of(&self, shared: Option<&SearchControl>) -> Self {
        match shared {
            Some(s) => {
                self.work.legs.fetch_add(1, AtomicOrdering::Relaxed);
                s.clone()
            }
            None => self.for_leg(),
        }
    }
    /// Whether this search has been cancelled or its scope aborted.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Relaxed) || self.abort.as_ref().is_some_and(|a| a.load(AtomicOrdering::Relaxed))
    }
    /// A copy of this control that also stops when `abort` becomes `true`,
    /// leaving the caller's `cancelled` untouched.
    pub fn with_abort(&self, abort: Arc<AtomicBool>) -> Self {
        debug_assert!(self.abort.is_none(), "with_abort overwrites an existing abort signal");
        Self {
            abort: Some(abort),
            ..self.clone()
        }
    }
    pub fn request_result(&self) -> Result<(), SearchStopped> {
        if self.is_cancelled() {
            Err(SearchStopped::Cancelled)
        } else if self.work.exhausted() {
            Err(SearchStopped::Exhausted)
        } else {
            Ok(())
        }
    }
    /// Charge one direction immediately before settling it. Failed searches
    /// keep their charge; cloning a control never resets the request counter.
    pub fn settle(&self, settled: usize) -> Option<SearchStopped> {
        if let Some(reason) = self.stop(settled) {
            return Some(reason);
        }
        let mut used = self.work.used.load(AtomicOrdering::Relaxed);
        loop {
            if used >= self.work.limit {
                return Some(SearchStopped::Exhausted);
            }
            match self
                .work
                .used
                .compare_exchange_weak(used, used + 1, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => used = actual,
            }
        }
        self.work.add_ancestors(1);
        None
    }
    pub fn stop(&self, settled: usize) -> Option<SearchStopped> {
        if self.is_cancelled() {
            Some(SearchStopped::Cancelled)
        } else if settled >= self.max_settled || self.work.exhausted() {
            Some(SearchStopped::Exhausted)
        } else {
            None
        }
    }
    /// `settle` for one search's loop, drawing its allowance a chunk at a time.
    pub fn batch(&self) -> WorkBatch<'_> {
        WorkBatch { control: self, reserved: 0 }
    }
}

/// Settled directions a `WorkBatch` takes from its allowance at once: a
/// search running holds at most this many more than it has settled.
pub const WORK_CHUNK: usize = 256;

/// One search's `SearchControl::settle`: it charges the allowance (and the
/// request's work) up to `WORK_CHUNK` directions at a time, and gives back
/// what it didn't settle when dropped. So a search stops where `settle`
/// would, and once dropped the work counted is what it settled, while its
/// loop touches shared counters once a chunk instead of every settle.
pub struct WorkBatch<'a> {
    control: &'a SearchControl,
    /// Directions charged but not yet settled.
    reserved: usize,
}
impl WorkBatch<'_> {
    /// `SearchControl::settle`, for the search this batch belongs to.
    #[inline]
    pub fn settle(&mut self, settled: usize) -> Option<SearchStopped> {
        if self.control.is_cancelled() {
            return Some(SearchStopped::Cancelled);
        }
        if settled >= self.control.max_settled {
            return Some(SearchStopped::Exhausted);
        }
        if self.reserved > 0 {
            self.reserved -= 1;
            return None;
        }
        self.refill()
    }
    /// Charge the next chunk, settling the first direction of it.
    #[cold]
    fn refill(&mut self) -> Option<SearchStopped> {
        let work = &self.control.work;
        let mut used = work.used.load(AtomicOrdering::Relaxed);
        let take = loop {
            if used >= work.limit {
                return Some(SearchStopped::Exhausted);
            }
            let take = WORK_CHUNK.min(work.limit - used);
            match work
                .used
                .compare_exchange_weak(used, used + take, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
            {
                Ok(_) => break take,
                Err(actual) => used = actual,
            }
        };
        work.add_ancestors(take);
        self.reserved = take - 1;
        None
    }
}
impl Drop for WorkBatch<'_> {
    fn drop(&mut self) {
        if self.reserved > 0 {
            let work = &self.control.work;
            work.used.fetch_sub(self.reserved, AtomicOrdering::Relaxed);
            work.sub_ancestors(self.reserved);
            self.reserved = 0;
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchStopped {
    Exhausted,
    Cancelled,
}

const PAGE_BITS: u32 = 12;
const PAGE: usize = 1 << PAGE_BITS;
/// Retain at most 32 MiB of reusable state, heap and turn-buffer allocations.
/// The fixed graph-sized page directory is separate from this budget.
pub(crate) const MAX_BYTES_KEPT: usize = 32 * 1024 * 1024;

/// One page's slot in the directory: its stamp beside its storage, so a
/// lookup reads one line. A slot stamped with the current search always
/// has its page.
struct PageSlot<T> {
    stamp: u32,
    data: Option<Box<[T; PAGE]>>,
}

/// Per-direction state in pages, valid only for the current search.
pub(crate) struct Pages<T: Copy> {
    slots: Vec<PageSlot<T>>,
    /// Never 0: a slot stamped 0 holds nothing for any search.
    cur: u32,
    held: usize,
    empty: T,
}

impl<T: Copy> Pages<T> {
    pub(crate) fn new(n: usize, empty: T) -> Self {
        let n_pages = n.div_ceil(PAGE);
        Pages {
            slots: (0..n_pages).map(|_| PageSlot { stamp: 0, data: None }).collect(),
            cur: 1,
            held: 0,
            empty,
        }
    }

    pub(crate) fn ensure(&mut self, n: usize) {
        let n = n.div_ceil(PAGE);
        if n > self.slots.len() {
            self.slots.resize_with(n, || PageSlot { stamp: 0, data: None });
        }
    }

    fn directory_bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<PageSlot<T>>()
    }

    /// A new search: everything reads as empty again.
    pub(crate) fn reset(&mut self) {
        if self.bytes() > MAX_BYTES_KEPT {
            self.release();
        }
        if self.cur == u32::MAX {
            self.slots.iter_mut().for_each(|s| s.stamp = 0);
            self.cur = 0;
        }
        self.cur += 1;
    }

    pub(crate) fn release(&mut self) {
        self.slots.iter_mut().for_each(|s| *s = PageSlot { stamp: 0, data: None });
        self.held = 0;
    }

    #[inline(always)]
    pub(crate) fn get(&self, de: u32) -> T {
        let slot = &self.slots[(de >> PAGE_BITS) as usize];
        match &slot.data {
            Some(page) if slot.stamp == self.cur => page[de as usize & (PAGE - 1)],
            _ => self.empty,
        }
    }

    #[inline(always)]
    pub(crate) fn set(&mut self, de: u32, v: T) {
        let p = (de >> PAGE_BITS) as usize;
        let cur = self.cur;
        let slot = &mut self.slots[p];
        if slot.stamp == cur
            && let Some(page) = &mut slot.data
        {
            page[de as usize & (PAGE - 1)] = v;
        } else {
            self.page_for(p)[de as usize & (PAGE - 1)] = v;
        }
    }

    /// Page `p` made current: emptied, or allocated empty.
    #[cold]
    #[inline(never)]
    fn page_for(&mut self, p: usize) -> &mut [T; PAGE] {
        let (cur, empty) = (self.cur, self.empty);
        let slot = &mut self.slots[p];
        slot.stamp = cur;
        match &mut slot.data {
            Some(page) => {
                page.fill(empty);
                page
            }
            data @ None => {
                self.held += 1;
                // Built on the heap: a page is too big for the stack.
                let page: Box<[T; PAGE]> = vec![empty; PAGE].into_boxed_slice().try_into().ok().expect("a page's length");
                data.insert(page)
            }
        }
    }

    /// Every id set in this search, with its value (pages written this search, in id order).
    fn written(&self) -> impl Iterator<Item = (u32, T)> + '_ {
        self.slots.iter().enumerate().filter(|(_, s)| s.stamp == self.cur).flat_map(|(p, s)| {
            s.data
                .iter()
                .flat_map(move |page| page.iter().enumerate().map(move |(i, &v)| (((p << PAGE_BITS) | i) as u32, v)))
        })
    }

    /// Bytes of state held now.
    pub(crate) fn bytes(&self) -> usize {
        self.held * PAGE * std::mem::size_of::<T>()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Item {
    key: f32,
    /// The cost so far when pushed: a stale entry is one that's since been beaten.
    d: f32,
    de: u32,
}
impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        // A min-heap on key.
        o.key.partial_cmp(&self.key).unwrap_or(Ordering::Equal)
    }
}

impl heap::Keyed for Item {
    #[inline]
    fn key(&self) -> f32 {
        self.key
    }
}

/// A point search's queue, kept between searches.
#[derive(Default)]
struct Queue(Oct<Item>);

impl Queue {
    #[cfg(test)]
    fn new() -> Self {
        Self::default()
    }
    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.0.capacity()
    }
    #[cfg(test)]
    fn reserve(&mut self, more: usize) {
        self.0.reserve(more);
    }
    fn clear(&mut self) {
        self.0.clear();
    }
    #[cfg(test)]
    #[inline]
    fn push(&mut self, item: Item) {
        self.0.push(item.key, item);
    }
    #[cfg(test)]
    #[inline]
    fn pop(&mut self) -> Option<Item> {
        self.0.pop().map(|(_, item)| item)
    }
}

pub struct Found {
    pub weight: f32,
    /// Directions travelled, in order; the first and last are partial.
    pub des: Vec<u32>,
    /// Travel-relative sides, aligned with des; empty for ordinary searches.
    pub sides: Vec<u8>,
    /// The trip stays on one stretch.
    pub same_edge: bool,
    /// How many directions were settled (the work done).
    pub settled: usize,
}

impl Found {
    /// What the route's stretches cost alone: their shares at the ends, and
    /// on a sided walk each side's factor. The rest of its weight is what
    /// its turns and crossings cost.
    pub fn stretch_cost(&self, m: &Metric, src: &Snap, dst: &Snap) -> f64 {
        let n = self.des.len();
        let mut sum = 0.0;
        for (i, &de) in self.des.iter().enumerate() {
            let forward = de & 1 == 0;
            let share = if n == 1 {
                (dst.frac - src.frac).abs()
            } else if i == 0 {
                if forward { 1.0 - src.frac } else { src.frac }
            } else if i == n - 1 {
                if forward { dst.frac } else { 1.0 - dst.frac }
            } else {
                1.0
            };
            let factor = self.sides.get(i).map_or(1.0, |&side| sides::factor(m, de, side));
            sum += f64::from(m.weight(de) * factor) * share;
        }
        sum
    }
}

enum TurnTableAttempt {
    Done(Option<Found>),
    Fallback(usize),
}

/// Verifies in `O(found.des.len())` that every edge weight (including any
/// active overlay) and consecutive turn on `found` under `m` is finite and
/// bit-identical to `base_m`, certifying exact global optimality of `found`
/// whenever `cost::exact_dominance(&base_m.p, &m.p)` holds.
fn verify_zero_touch(m: &Metric, base_m: &Metric, found: &Found, turns_identical: bool) -> bool {
    if found.des.is_empty() {
        return false;
    }
    if m.has_overlay() && found.des.iter().any(|&de| m.overlay_penalty(de >> 1) != 0.0) {
        return false;
    }
    let mut m_reader = m.fast_reader();
    let mut base_reader = base_m.fast_reader();
    for &de in &found.des {
        let w_m = m_reader.weight(de);
        let w_b = base_reader.weight(de);
        if !w_m.is_finite() || w_m.to_bits() != w_b.to_bits() {
            return false;
        }
    }
    if turns_identical {
        debug_assert!(found.des.windows(2).all(|w| {
            let t_m = m.turn(w[0], w[1]);
            let t_b = base_m.turn(w[0], w[1]);
            t_m.is_finite() && t_m.to_bits() == t_b.to_bits()
        }));
    } else {
        for w in found.des.windows(2) {
            let t_m = m.turn(w[0], w[1]);
            let t_b = base_m.turn(w[0], w[1]);
            if !t_m.is_finite() || t_m.to_bits() != t_b.to_bits() {
                return false;
            }
        }
    }
    true
}

struct RouteQuery<'a, 'g> {
    g: &'a Graph,
    m: &'a Metric<'g>,
    src: &'a Snap,
    dst: &'a Snap,
    skip_memo: bool,
    allow_tt_potential: bool,
    prefer_tt_on_exact_sw: bool,
}

struct RouteWorkspace<'a, M: Machine, L: Labels<M::S>> {
    scratch: &'a std::cell::RefCell<potential::Query>,
    blend: &'a std::cell::RefCell<potential::Query>,
    dist: &'a std::cell::RefCell<potential::Query>,
    tt_pot: &'a std::cell::RefCell<potential_tt::Query>,
    machine: &'a M,
    labels: &'a mut L,
    heap: &'a mut Oct<<M::S as Stage>::Entry>,
}

pub struct Search {
    /// (cost so far, the direction it came from) per direction.
    state: Pages<(f32, u32)>,
    heap: Queue,
    /// Turn costs out of the junction being settled.
    turns: Vec<f32>,
    /// A lazy point search's weights, stamped per search (`weights::Memo`).
    weight_memo: weights::Memo,
    rings: sides::Rings,
    /// The last search stopped at the limit on its work, not for want of a way.
    pub gave_up: bool,
    /// Work done by the last point search, including an unsuccessful one.
    pub settled: usize,
    pub control: SearchControl,
    pub stopped: Option<SearchStopped>,
    /// The potential's scratch, when the metric has one.
    pub potential: potential::Query,
    /// The blended profile's, when the estimate has one.
    pub blend: potential::Query,
    /// Lazy scratch for the physical-distance hierarchy (`SWDIST01`), only
    /// allocated when both `secondary` and `dist` run simultaneously.
    pub dist: potential::Query,
    /// Scratch space for direct Turn-Table CCH queries.
    turn_table: crate::hierarchy::turn_table::Query,
    /// Scratch space for port-level Turn-Table CCH potentials in A*.
    pub tt_potential: potential_tt::Query,
    /// Diagnostic toggle: when true, bypass Turn-Table CCH and run A* (for A/B tests).
    pub disable_turn_tables: bool,
    /// Diagnostic toggle: when true, bypass Turn-Table CCH potentials in A* (for A/B tests).
    pub disable_tt_potential: bool,
    /// Diagnostic toggle: when true, bypass certified detour-cap retry elimination (for A/B tests).
    pub disable_retry_elim: bool,
    /// Number of detour-cap retry rungs eliminated by certified dual bounds in the last `capped` call.
    pub last_retry_rungs_eliminated: usize,
    /// Outcome of the most recent `route` call's Turn-Table CCH check.
    pub last_turn_table: crate::hierarchy::turn_table::Outcome,
    /// After a search past pass-by points (`route_passing`): the most
    /// of them any way it explored had passed, in order. When it found no
    /// route, the next one is the first no way could pass.
    pub stages_reached: usize,
}

impl Search {
    pub fn new(g: &Graph) -> Self {
        Search {
            state: Pages::new(g.n_edges() * 2 + g.via_states.len(), (INF, NONE)),
            heap: Queue::default(),
            turns: Vec::new(),
            weight_memo: weights::Memo::default(),
            rings: sides::Rings::default(),
            gave_up: false,
            settled: 0,
            control: SearchControl::default(),
            stopped: None,
            potential: potential::Query::default(),
            blend: potential::Query::default(),
            dist: potential::Query::default(),
            turn_table: crate::hierarchy::turn_table::Query::default(),
            tt_potential: potential_tt::Query::default(),
            disable_turn_tables: false,
            disable_tt_potential: false,
            disable_retry_elim: false,
            last_retry_rungs_eliminated: 0,
            last_turn_table: crate::hierarchy::turn_table::Outcome::Ineligible,
            stages_reached: 0,
        }
    }

    /// Retained state, heap and turn-buffer bytes (excluding the fixed page directory).
    pub fn bytes(&self) -> usize {
        self.rings.bytes()
            + self.state.bytes()
            + self.heap.0.bytes()
            + self.turns.capacity() * std::mem::size_of::<f32>()
            + self.weight_memo.bytes()
            + self.potential.bytes()
            + self.blend.bytes()
            + self.dist.bytes()
            + self.turn_table.bytes()
            + self.tt_potential.bytes()
    }

    /// Return an idle workspace to its retention budget. Call after consuming
    /// the result, before pooling it; small searches keep all their allocations.
    pub fn trim(&mut self) {
        if self.bytes() > MAX_BYTES_KEPT {
            self.state.release();
            self.rings = sides::Rings::default();
            self.heap.clear();
            self.heap.0.shrink_to_fit();
            self.turns.clear();
            self.turns.shrink_to_fit();
            self.weight_memo.release();
            self.potential = potential::Query::default();
            self.blend = potential::Query::default();
            self.dist = potential::Query::default();
            self.turn_table = crate::hierarchy::turn_table::Query::default();
            self.tt_potential = potential_tt::Query::default();
        } else {
            self.turn_table.trim();
            self.tt_potential.trim();
        }
    }

    pub fn directory_bytes(&self) -> usize {
        self.state.directory_bytes()
    }

    /// Climb-only exact minimum cost for a pinned-exact `SWTTCH03` rung
    /// (`base_m.p.distance_influence`), reusing `self.turn_table` scratch space
    /// without shortcut unpacking.
    pub(crate) fn parametric_exact_min_cost(
        &mut self,
        tt: &crate::hierarchy::TurnTable,
        g: &Graph,
        base_m: &Metric,
        src: &Snap,
        dst: &Snap,
    ) -> (Option<f32>, usize) {
        self.turn_table.parametric_exact_min_cost(tt, g, base_m, src, dst, &self.control)
    }

    pub fn route(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> Option<Found> {
        let prior_settled = match self.try_turn_table(g, m, src, dst) {
            TurnTableAttempt::Done(res) => return res,
            TurnTableAttempt::Fallback(settled) => settled,
        };
        let mut found = self.route_astar(g, m, src, dst, true);
        if prior_settled > 0 {
            self.settled += prior_settled;
            if let Some(ref mut f) = found {
                f.settled += prior_settled;
            }
        }
        found
    }

    /// Runs A* directly without attempting direct Turn-Table CCH (used by
    /// `alternatives` Phase 2 where primary-corridor penalties guarantee a
    /// zero-touch miss, while still allowing TT-Potential A* when it beats `SWWGHT04`).
    pub(crate) fn route_without_direct_tt(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> Option<Found> {
        self.last_turn_table = crate::hierarchy::turn_table::Outcome::Ineligible;
        self.route_astar(g, m, src, dst, false)
    }

    fn route_astar(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, prefer_tt_on_exact_sw: bool) -> Option<Found> {
        if m.is_car() {
            self.drive(g, m, src, dst, prefer_tt_on_exact_sw)
        } else {
            let reader = m.fast_reader();
            let skip_memo = reader.is_paged();
            let reader = std::cell::RefCell::new(reader);
            let w = |de| reader.borrow_mut().weight(de);
            if m.sided() {
                self.route_with::<false, true>(g, m, src, dst, skip_memo, false, false, w)
            } else if m.has_via_bans() {
                self.route_with::<true, false>(g, m, src, dst, skip_memo, true, prefer_tt_on_exact_sw, w)
            } else {
                self.route_with::<false, false>(g, m, src, dst, skip_memo, true, prefer_tt_on_exact_sw, w)
            }
        }
    }

    /// Dispatches eligible single-leg queries to direct Turn-Table CCH (exact,
    /// overlay-only zero-touch, or penalty-only certifying zero-touch),
    /// returning `Done(result)` when provably exact or `Fallback(settled)` to
    /// fall back to A* while preserving the TT-CCH settle count in telemetry.
    fn try_turn_table(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> TurnTableAttempt {
        use crate::hierarchy::turn_table::{Outcome, QueryResult};
        if self.disable_turn_tables || src.dir.is_some() || dst.dir.is_some() {
            self.last_turn_table = Outcome::Ineligible;
            return TurnTableAttempt::Fallback(0);
        }
        if m.sided() || m.p.alleycat || !m.nonnegative_turns() {
            self.last_turn_table = Outcome::Ineligible;
            return TurnTableAttempt::Fallback(0);
        }
        if m.is_car() {
            if !m.p.car_turn_per_km.is_finite() || m.p.car_turn_per_km > 0.0 || !crate::car::knobs().nonnegative() {
                self.last_turn_table = Outcome::Ineligible;
                return TurnTableAttempt::Fallback(0);
            }
        } else if let Some(view) = m.rider_view()
            && (m.p.alleycat || view.is_everywhere() || !view.areas().is_empty())
        {
            self.last_turn_table = Outcome::Ineligible;
            return TurnTableAttempt::Fallback(0);
        }

        enum TableMode<'a, 'g> {
            Exact(&'a crate::hierarchy::TurnTable),
            OverlayOnly(&'a crate::hierarchy::TurnTable),
            Certifying {
                table: &'a crate::hierarchy::TurnTable,
                base: &'a Metric<'g>,
                turns_identical: bool,
            },
        }

        let mode = if let Some(tt) = m.turn_table.as_deref() {
            if m.has_overlay() {
                // Zero-touch overlay certification requires an exact (unthinned) table:
                // refuse unpinned intermediate `d` on parametric `SWTTCH03` sidecars.
                if tt.parametric_spec().is_some_and(|s| !s.is_pinned_exact(m.p.distance_influence)) {
                    self.last_turn_table = Outcome::Ineligible;
                    return TurnTableAttempt::Fallback(0);
                }
                TableMode::OverlayOnly(tt)
            } else {
                TableMode::Exact(tt)
            }
        } else if let Some(cert) = m.certifying_turn_table.as_deref() {
            if cert.table.parametric_spec().is_some_and(|s| !s.is_pinned_exact(cert.base.p.distance_influence)) {
                self.last_turn_table = Outcome::Ineligible;
                return TurnTableAttempt::Fallback(0);
            }
            let Some(dom) = crate::cost::exact_dominance(&cert.base.p, &m.p) else {
                self.last_turn_table = Outcome::Ineligible;
                return TurnTableAttempt::Fallback(0);
            };
            TableMode::Certifying {
                table: &cert.table,
                base: &cert.base,
                turns_identical: dom.turns_identical,
            }
        } else {
            self.last_turn_table = Outcome::Ineligible;
            return TurnTableAttempt::Fallback(0);
        };

        if let Some(reason) = self.control.stop(0) {
            self.stopped = Some(reason);
            self.gave_up = reason == SearchStopped::Exhausted;
            self.settled = 0;
            self.last_turn_table = Outcome::Used;
            return TurnTableAttempt::Done(None);
        }
        self.gave_up = false;
        self.stopped = None;
        self.stages_reached = 0;

        let unoverlaid;
        let (tt, base_m) = match mode {
            TableMode::Exact(tt) => (tt, m),
            TableMode::OverlayOnly(tt) => {
                unoverlaid = m.without_overlay();
                (tt, &unoverlaid)
            }
            TableMode::Certifying { table, base, .. } => (table, base),
        };

        match self.turn_table.route(tt, g, base_m, src, dst, &self.control) {
            QueryResult::Found(found) => {
                let certified = match mode {
                    TableMode::Exact(_) => true,
                    TableMode::OverlayOnly(_) => !found.des.is_empty() && found.des.iter().all(|&de| m.overlay_penalty(de >> 1) == 0.0),
                    TableMode::Certifying { turns_identical, .. } => {
                        let enclave_ok = !m.is_car()
                            || (crate::car::area_of(g, src.edge).is_none() && crate::car::area_of(g, dst.edge).is_none())
                            || crate::car::Ends::of(m, src.edge, dst.edge) == crate::car::Ends::at(g, src.edge, dst.edge);
                        enclave_ok && verify_zero_touch(m, base_m, &found, turns_identical)
                    }
                };
                if !certified {
                    self.last_turn_table = Outcome::Ineligible;
                    return TurnTableAttempt::Fallback(found.settled);
                }
                self.settled = found.settled;
                self.last_turn_table = Outcome::Used;
                TurnTableAttempt::Done(Some(found))
            }
            QueryResult::NoRoute { settled } => {
                if m.is_car() {
                    let ends = crate::car::Ends::of(m, src.edge, dst.edge);
                    let already_covered = (crate::car::area_of(g, src.edge).is_some() || crate::car::area_of(g, dst.edge).is_some())
                        && ends == crate::car::Ends::at(g, src.edge, dst.edge);
                    if !ends.is_empty() && !already_covered {
                        self.last_turn_table = Outcome::NoPublicRoute;
                        return TurnTableAttempt::Fallback(settled);
                    }
                }
                self.settled = settled;
                self.last_turn_table = Outcome::Used;
                TurnTableAttempt::Done(None)
            }
            QueryResult::Stopped { reason, settled } => {
                self.settled = settled;
                self.stopped = Some(reason);
                self.gave_up = reason == SearchStopped::Exhausted;
                self.last_turn_table = Outcome::Used;
                TurnTableAttempt::Done(None)
            }
            QueryResult::Fallback { reason, settled } => {
                self.last_turn_table = reason;
                TurnTableAttempt::Fallback(settled)
            }
        }
    }

    /// A drive: the car's via-way bans, and the ends-only rule.
    /// A private or `destination` direction is usable only in the ends-only
    /// area the drive starts or ends in, looked up once here. The check is
    /// this search's own weight callback, which `route_with` reads wherever
    /// it relaxes a stretch; it never enters the metric's weights, which
    /// every request on the map shares.
    fn drive(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, prefer_tt_on_exact_sw: bool) -> Option<Found> {
        // fewer-turns prices a turn by the leg's length: this leg's own
        // copy of the model, never the shared one.
        let leg;
        let m = if m.p.car_turn_per_km > 0.0 {
            leg = m.for_drive_leg(haversine(src.point, dst.point));
            &leg
        } else {
            m
        };
        let ends = crate::car::Ends::of(m, src.edge, dst.edge);
        let allow_tt_potential = ends.is_empty();
        let reader = std::cell::RefCell::new(m.fast_reader());
        let weight = |de| {
            let w = reader.borrow_mut().weight(de);
            if !w.is_finite() || ends.admits(g, de) { w } else { INF }
        };
        if m.has_via_bans() {
            self.route_with::<true, false>(g, m, src, dst, false, allow_tt_potential, prefer_tt_on_exact_sw, weight)
        } else {
            self.route_with::<false, false>(g, m, src, dst, false, allow_tt_potential, prefer_tt_on_exact_sw, weight)
        }
    }

    /// Loop legs use the same search and turn rules with an extra nonnegative
    /// street cost. The base metric and its admissible bounds stay unchanged.
    pub fn route_penalized(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, used: &HashSet<u32>) -> Option<Found> {
        let weight = |de| m.weight(de) * if used.contains(&(de >> 1)) { 8.0 } else { 1.0 };
        let allow_tt_potential = !m.is_car();
        if m.sided() {
            self.route_with::<false, true>(g, m, src, dst, false, false, false, weight)
        } else if m.has_via_bans() {
            self.route_with::<true, false>(g, m, src, dst, false, allow_tt_potential, false, weight)
        } else {
            self.route_with::<false, false>(g, m, src, dst, false, allow_tt_potential, false, weight)
        }
    }

    /// A sketch corridor adds nonnegative costs, or closes streets outside
    /// it. Keep the model's access, turns and via-way history in one search.
    /// `extra` must be nonnegative (infinity is allowed), preserving bounds.
    pub fn route_corridor(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, extra: impl Fn(u32) -> f32) -> Option<Found> {
        let weight = |de| m.weight(de) + extra(de);
        let allow_tt_potential = !m.is_car();
        if m.sided() {
            self.route_with::<false, true>(g, m, src, dst, false, false, false, weight)
        } else if m.has_via_bans() {
            self.route_with::<true, false>(g, m, src, dst, false, allow_tt_potential, true, weight)
        } else {
            self.route_with::<false, false>(g, m, src, dst, false, allow_tt_potential, true, weight)
        }
    }

    /// The search, with the potential's scratch lent to the leg's estimate,
    /// and the search's own labels and queue to its one stage.
    #[allow(clippy::too_many_arguments)]
    fn route_with<const VIA: bool, const SIDES: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        skip_memo: bool,
        allow_tt_potential: bool,
        prefer_tt_on_exact_sw: bool,
        weight: impl Fn(u32) -> f32,
    ) -> Option<Found> {
        let scratch = std::cell::RefCell::new(std::mem::take(&mut self.potential));
        let blend = std::cell::RefCell::new(std::mem::take(&mut self.blend));
        let dist = std::cell::RefCell::new(std::mem::take(&mut self.dist));
        let tt_pot = std::cell::RefCell::new(std::mem::take(&mut self.tt_potential));
        self.trim();
        let mut labels = std::mem::replace(&mut self.state, Pages::new(0, (INF, NONE)));
        let mut heap = std::mem::take(&mut self.heap.0);
        let found = self.route_inner::<VIA, SIDES, Plain, _>(
            RouteQuery {
                g,
                m,
                src,
                dst,
                skip_memo,
                allow_tt_potential,
                prefer_tt_on_exact_sw,
            },
            weight,
            RouteWorkspace {
                scratch: &scratch,
                blend: &blend,
                dist: &dist,
                tt_pot: &tt_pot,
                machine: &Plain,
                labels: &mut labels,
                heap: &mut heap,
            },
        );
        self.state = labels;
        self.heap.0 = heap;
        self.potential = scratch.into_inner();
        self.blend = blend.into_inner();
        self.dist = dist.into_inner();
        self.tt_potential = tt_pot.into_inner();
        found
    }

    /// The model's best route from `src` to `dst` passing each of `passes` in
    /// order: one search over (direction, points passed so far), with the leg's own estimate
    /// at every stage, so the hierarchy potentials and the long-leg
    /// weighting work as on any leg. It never turns back on a stretch (no
    /// U-turn), nor rides a direction `passes` bans. Not for drives: None.
    /// `stages_reached` says how far a search that found nothing got.
    pub fn route_passing(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, passes: &crate::pass::Passes) -> Option<Found> {
        let reader = std::cell::RefCell::new(m.fast_reader());
        self.route_passing_with(g, m, src, dst, passes, |de| reader.borrow_mut().weight(de))
    }

    /// `route_passing` for a loop's leg (`loops::plan_past`): streets in
    /// `used` cost eight times as much, as `route_penalized`'s do. The
    /// estimate stays the model's own, so it still bounds.
    pub fn route_passing_penalized(
        &mut self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        passes: &crate::pass::Passes,
        used: &HashSet<u32>,
    ) -> Option<Found> {
        self.route_passing_with(g, m, src, dst, passes, |de| m.weight(de) * if used.contains(&(de >> 1)) { 8.0 } else { 1.0 })
    }

    fn route_passing_with(
        &mut self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        passes: &crate::pass::Passes,
        weight: impl Fn(u32) -> f32,
    ) -> Option<Found> {
        if m.is_car() {
            self.stages_reached = 0;
            return None;
        }
        if m.sided() {
            self.route_staged::<false, true>(g, m, src, dst, passes, weight)
        } else if m.has_via_bans() {
            self.route_staged::<true, false>(g, m, src, dst, passes, weight)
        } else {
            self.route_staged::<false, false>(g, m, src, dst, passes, weight)
        }
    }

    fn route_staged<const VIA: bool, const SIDES: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        src: &Snap,
        dst: &Snap,
        passes: &crate::pass::Passes,
        weight: impl Fn(u32) -> f32,
    ) -> Option<Found> {
        let scratch = std::cell::RefCell::new(std::mem::take(&mut self.potential));
        let blend = std::cell::RefCell::new(std::mem::take(&mut self.blend));
        let dist = std::cell::RefCell::new(std::mem::take(&mut self.dist));
        let tt_pot = std::cell::RefCell::new(std::mem::take(&mut self.tt_potential));
        self.trim();
        let mut labels = StagedLabels::new(g.n_edges() * 2 + g.via_states.len());
        let mut heap = Oct::new();
        let found = self.route_inner::<VIA, SIDES, crate::pass::Passes, _>(
            RouteQuery {
                g,
                m,
                src,
                dst,
                skip_memo: false,
                allow_tt_potential: false,
                prefer_tt_on_exact_sw: false,
            },
            weight,
            RouteWorkspace {
                scratch: &scratch,
                blend: &blend,
                dist: &dist,
                tt_pot: &tt_pot,
                machine: passes,
                labels: &mut labels,
                heap: &mut heap,
            },
        );
        self.potential = scratch.into_inner();
        self.blend = blend.into_inner();
        self.dist = dist.into_inner();
        self.tt_potential = tt_pot.into_inner();
        found
    }

    fn route_inner<const VIA: bool, const SIDES: bool, M: Machine, L: Labels<M::S>>(
        &mut self,
        q: RouteQuery<'_, '_>,
        weight: impl Fn(u32) -> f32,
        ws: RouteWorkspace<'_, M, L>,
    ) -> Option<Found> {
        let RouteQuery {
            g,
            m,
            src,
            dst,
            skip_memo,
            allow_tt_potential,
            prefer_tt_on_exact_sw,
        } = q;
        let RouteWorkspace {
            scratch,
            blend: blend_scratch,
            dist: dist_scratch,
            tt_pot,
            machine,
            labels,
            heap,
        } = ws;
        #[cfg(feature = "lazy-profile")]
        let _profile = lazy_profile::begin(m);
        let cached = m.is_cached() || skip_memo;
        #[cfg(feature = "lazy-profile")]
        let cached = cached || crate::env::var_os("PROFILE_UNCACHED").is_some();
        if !cached {
            self.weight_memo.begin();
        }
        let weights = weights::Weights::new(cached, weight, &self.weight_memo);
        let weight = |de| weights.get(de);
        // The bike's via-way states, or the car's (which can be more).
        let via = g.via_tables(m.is_car());
        if SIDES {
            labels.grow(sides::offset(g) as usize + g.n_edges() * 2);
            self.rings.reset();
        }
        if VIA {
            labels.grow(via.len());
        }
        labels.clear_all();
        heap.clear();
        self.gave_up = false;
        self.settled = 0;
        self.stopped = None;
        self.stages_reached = 0;
        let start = M::S::default();
        let entry = <M::S as Stage>::entry;
        let push = |heap: &mut Oct<_>, e| heap.push(heap::Keyed::key(&e), e);
        if let Some(reason) = self.control.stop(0) {
            self.stopped = Some(reason);
            self.gave_up = reason == SearchStopped::Exhausted;
            return None;
        }
        let target = dst.point;
        let k = m.min_per_m;
        let (es, et) = (src.edge, dst.edge);
        let (sf, sb) = (es * 2, es * 2 + 1);
        let (tf, tb) = (et * 2, et * 2 + 1);
        let (wf, wb) = (weight(tf), weight(tb));
        let he_t = g.hot_edge(et as usize);
        let (enter_f, enter_b) = (he_t.from, he_t.to);
        let partial = |de, share| if m.usable(de) { portion(weight(de), share) } else { INF };
        // Port-level Turn-Table CCH potential (`SWTTCH02` / pinned-exact `SWTTCH03`):
        // used when eligible and predicted to beat `SWWGHT04` (always on pinned
        // `SWTTCH03` retry rungs or without a matching `.w`, and on non-short
        // localized bike-crossing queries when an exact `.w` exists).
        let straight_m = haversine(src.point, target);
        let tt_src = if !SIDES && !M::STAGED && potential_tt::should_use_tt_potential(m, prefer_tt_on_exact_sw, straight_m) {
            potential_tt::resolve_source(m, allow_tt_potential, self.disable_turn_tables, self.disable_tt_potential)
        } else {
            None
        };
        let tt_dst_seeds = [
            if dst.allows(tf) && wf.is_finite() { portion(wf, dst.frac) } else { INF },
            if dst.allows(tb) && wb.is_finite() { portion(wb, 1.0 - dst.frac) } else { INF },
        ];
        let mut tt_active_init = false;
        let mut widen_tt = INF;
        if let Some(ref ts) = tt_src {
            let src_ok = [src.allows(sf) && weight(sf).is_finite(), src.allows(sb) && weight(sb).is_finite()];
            let mut qtt = tt_pot.borrow_mut();
            if qtt.prepare_bounded(ts, g, es, src_ok, et, tt_dst_seeds, 2.0, 600.0, &self.control) {
                tt_active_init = true;
                let c = qtt.cutoff();
                if c.is_finite() {
                    widen_tt = c * potential_tt::TT_LOWER_BOUND_SCALE;
                }
            } else if self.control.is_cancelled() {
                self.stopped = Some(SearchStopped::Cancelled);
                return None;
            }
        }
        let tt_active = std::cell::Cell::new(tt_active_init);
        // A customized junction hierarchy: the way on over stretches alone,
        // from either end of the last stretch with its share of it. Turns and
        // crossings are left out, or only their least, so it's used only where
        // none costs less than nothing.
        let pot = if tt_active_init || !m.bounded_by_potential() {
            None
        } else {
            m.potential.as_ref()
        };
        // Symmetric physical-distance hierarchy (`SWDIST01`): exact network
        // distance lower bounds for loose custom profiles and un-pooled profiles.
        let dist_pot = if tt_active_init || !m.bounded_by_potential() || !m.nonnegative_turns() {
            None
        } else {
            m.dist_potential.as_deref().filter(|d| d.admits_metric(m))
        };
        // A blend of two profiles' potentials (`hierarchy::Pool`'s `blend`):
        // the second seeded as the first, so the two parts' shares of the last
        // stretch add up to its weight.
        let blend = pot.and_then(|e| e.blend.as_ref());
        // A second certified lower bound for loose custom profiles (`max(b1, b2)`),
        // mutually exclusive with `blend` and reusing `blend_scratch`.
        let secondary = if blend.is_none() {
            pot.and_then(|_| m.secondary_potential.as_ref().filter(|e| e.blend.is_none()))
        } else {
            None
        };
        let seeds = pot.map(|_| {
            [
                (enter_f, if dst.allows(tf) { partial(tf, dst.frac) } else { INF }),
                (enter_b, if dst.allows(tb) { partial(tb, 1.0 - dst.frac) } else { INF }),
            ]
        });
        // A way on to the finish runs at least the straight line to it, less
        // the last stretch (whose share the potential's seeds already carry):
        // what an estimate's weight a metre is added for (`cost::bound`).
        let last_m = f64::from(he_t.len);
        let cos_target = target[1].to_radians().cos();
        // The potential bounded by the start's own: a key from here
        // on may be an entry's whose estimate was cut off, so the search
        // widens to the whole potential before it pops one (below).
        let mut widen_1 = INF;
        let mut widen_2 = INF;
        let mut use_primary = pot.is_some();
        let mut use_secondary = false;
        if let (Some(e), Some(seeds)) = (pot, &seeds) {
            let he_s = g.hot_edge(es as usize);
            let from = [he_s.from, he_s.to];
            let mut q = scratch.borrow_mut();
            match potential_margin(e, M::STAGED) {
                Some((scale, extra)) => {
                    q.prepare_bounded(&e.potentials, &from, seeds, scale, extra);
                    widen_1 = q.cutoff() / e.divide * LOWER_BOUND_SCALE;
                }
                None => q.prepare(&e.potentials, seeds),
            }
            drop(q);
            if let Some((b, _)) = blend {
                blend_scratch.borrow_mut().prepare(b, seeds);
            } else if let Some(e2) = secondary {
                let mut q2 = blend_scratch.borrow_mut();
                match potential_margin(e2, M::STAGED) {
                    Some((scale, extra)) => {
                        q2.prepare_bounded(&e2.potentials, &from, seeds, scale, extra);
                        widen_2 = q2.cutoff() / e2.divide * LOWER_BOUND_SCALE;
                    }
                    None => q2.prepare(&e2.potentials, seeds),
                }
                drop(q2);
                // Origin-gate secondary bound at usable start junctions so a weak
                // secondary bound pays zero per-node overhead in the A* loop.
                let (mut s1, mut s2) = (INF, INF);
                for (de, v) in [(es * 2, he_s.to), (es * 2 + 1, he_s.from)] {
                    if !m.usable(de) || !src.allows(de) {
                        continue;
                    }
                    let rem_m = if e.per_m > 0.0 || e2.per_m > 0.0 {
                        (haversine(g.coord(v), target) - last_m).max(0.0) as f32
                    } else {
                        0.0
                    };
                    let b1 = scratch.borrow_mut().get(&e.potentials, v) / e.divide + e.per_m * rem_m;
                    let b2 = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide + e2.per_m * rem_m;
                    s1 = s1.min(b1);
                    s2 = s2.min(b2);
                }
                if s1.is_finite() && s1 > 0.0 {
                    if !s2.is_finite() || s2 >= s1 * 0.95 {
                        use_secondary = true;
                        if s2.is_finite() && s2 > s1 * 1.25 {
                            use_primary = false;
                        }
                    }
                } else if s1 == 0.0 && (!s2.is_finite() || s2 > 0.0) {
                    use_secondary = true;
                }
                if !use_primary {
                    widen_1 = INF;
                }
                if !use_secondary {
                    widen_2 = INF;
                }
            }
        }
        let active_pot = if use_primary { pot } else { None };
        let active_secondary = if use_secondary { secondary } else { None };
        let need_per_m = active_pot.is_some_and(|e| e.per_m > 0.0) || active_secondary.is_some_and(|e| e.per_m > 0.0);
        // Tight built-in profiles (`divide <= 1.05 && per_m == 0`) and blends
        // skip the distance hierarchy completely at zero per-query overhead.
        let dist_eligible = dist_pot.is_some()
            && blend.is_none()
            && (k > 0.0 || need_per_m)
            && match (active_pot, active_secondary) {
                (None, None) => true,
                (Some(e), None) => e.divide > 1.05 || e.per_m > 0.0,
                (None, Some(e2)) => e2.divide > 1.05 || e2.per_m > 0.0,
                (Some(e1), Some(e2)) => e1.divide > 1.05 || e1.per_m > 0.0 || e2.divide > 1.05 || e2.per_m > 0.0,
            };
        // Reuse `blend_scratch` whenever neither `blend` nor `secondary` is active;
        // allocate `dist_scratch` only when both `secondary` and `dist` run together.
        let dist_q: &std::cell::RefCell<potential::Query> = if blend.is_none() && !use_secondary { blend_scratch } else { dist_scratch };
        let (uf, ub) = if dist_eligible {
            (m.usable(tf) && dst.allows(tf), m.usable(tb) && dst.allows(tb))
        } else {
            (false, false)
        };
        let d_seeds = [(enter_f, if uf { 0.0f32 } else { INF }), (enter_b, if ub { 0.0f32 } else { INF })];
        let min_last_m = if dist_eligible {
            let sf_share = dst.frac.clamp(0.0, 1.0);
            let sb_share = (1.0 - dst.frac).clamp(0.0, 1.0);
            match (uf, ub) {
                (true, true) => crate::hierarchy::customize::f32_down(last_m * sf_share.min(sb_share)),
                (true, false) => crate::hierarchy::customize::f32_down(last_m * sf_share),
                (false, true) => crate::hierarchy::customize::f32_down(last_m * sb_share),
                (false, false) => INF,
            }
        } else {
            0.0
        };
        let mut widen_d = INF;
        let mut use_dist = false;
        if dist_eligible && let Some(dp) = dist_pot {
            let he_s = g.hot_edge(es as usize);
            let from = [he_s.from, he_s.to];
            let mut qd = dist_q.borrow_mut();
            let unbounded_dist = M::STAGED || active_pot.is_some_and(|e| e.divide > 4.0) || active_secondary.is_some_and(|e| e.divide > 4.0);
            if unbounded_dist {
                qd.prepare(&dp.potentials, &d_seeds);
            } else {
                qd.prepare_bounded(&dp.potentials, &from, &d_seeds, 4.0, 4_000.0);
                let cutoff = qd.cutoff();
                let coeff = k.max(active_pot.map_or(0.0, |e| e.per_m)).max(active_secondary.map_or(0.0, |e| e.per_m));
                if cutoff.is_finite() && coeff > 0.0 {
                    widen_d = cutoff * coeff * (LOWER_BOUND_SCALE * 0.9999);
                }
            }
            drop(qd);
            let (mut cur_src, mut new_src) = (INF, INF);
            for (de, v) in [(es * 2, he_s.to), (es * 2 + 1, he_s.from)] {
                if !m.usable(de) || !src.allows(de) {
                    continue;
                }
                let hav_m = haversine(g.coord(v), target);
                let hav_rem = (hav_m - last_m).max(0.0) as f32;
                let p1 = active_pot.map(|e| scratch.borrow_mut().get(&e.potentials, v) / e.divide);
                let p2 = active_secondary.map(|e2| blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide);
                let cur_b1 = match (active_pot, p1) {
                    (Some(e), Some(v1)) => v1 + e.per_m * hav_rem,
                    _ => 0.0,
                };
                let cur_b2 = match (active_secondary, p2) {
                    (Some(e2), Some(v2)) => v2 + e2.per_m * hav_rem,
                    _ => 0.0,
                };
                let cur = (hav_m as f32 * k).max(cur_b1).max(cur_b2);
                let d_ends = dist_q.borrow_mut().get(&dp.potentials, v);
                let new = if !d_ends.is_finite() {
                    INF
                } else {
                    let new_b1 = match (active_pot, p1) {
                        (Some(e), Some(v1)) => v1 + e.per_m * d_ends,
                        _ => 0.0,
                    };
                    let new_b2 = match (active_secondary, p2) {
                        (Some(e2), Some(v2)) => v2 + e2.per_m * d_ends,
                        _ => 0.0,
                    };
                    ((d_ends + min_last_m) * k).max(new_b1).max(new_b2)
                };
                cur_src = cur_src.min(cur);
                new_src = new_src.min(new);
            }
            let min_gain = if (active_pot.is_none() && active_secondary.is_none()) || need_per_m {
                1.02
            } else {
                1.05
            };
            if !new_src.is_finite() || (cur_src.is_finite() && new_src >= cur_src * min_gain) || (cur_src == 0.0 && new_src > 0.0) {
                use_dist = true;
            } else {
                widen_d = INF;
            }
        }
        let mut widen_at = widen_1.min(widen_2).min(widen_d).min(widen_tt);
        let active_dist = if use_dist { dist_pot } else { None };
        let h = |v: u32| {
            if let Some(dp) = active_dist {
                let d_ends = dist_q.borrow_mut().get(&dp.potentials, v);
                if !d_ends.is_finite() {
                    return INF;
                }
                let dist_k = (d_ends + min_last_m) * k;
                return match (active_pot, active_secondary) {
                    (Some(e1), Some(e2)) => {
                        let b1 = scratch.borrow_mut().get(&e1.potentials, v) / e1.divide + e1.per_m * d_ends;
                        let b2 = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide + e2.per_m * d_ends;
                        dist_k.max(b1.max(b2))
                    }
                    (Some(e), None) => {
                        let b1 = scratch.borrow_mut().get(&e.potentials, v) / e.divide + e.per_m * d_ends;
                        dist_k.max(b1)
                    }
                    (None, Some(e2)) => {
                        let b2 = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide + e2.per_m * d_ends;
                        dist_k.max(b2)
                    }
                    (None, None) => dist_k,
                };
            }
            let at = g.coord(v);
            match (active_pot, active_secondary) {
                (Some(e), None) if e.per_m > 0.0 => {
                    let metres = haversine(at, target);
                    let mut more = e.per_m * (metres - last_m).max(0.0) as f32;
                    if let Some((b, share)) = blend {
                        more += share * blend_scratch.borrow_mut().get(b, v);
                    }
                    (metres as f32 * k).max(scratch.borrow_mut().get(&e.potentials, v) / e.divide + more)
                }
                // Nothing is added a metre, so the straight line matters only
                // where it could exceed the potential, and it rarely can: a
                // cheap bound no shorter than the line (`geo::line_at_most`)
                // settles it without the trigonometry. `as f32` and the
                // product with a k of zero or more keep the order, so where
                // the bound's cost is no more than the potential the line's
                // isn't either, and the greater of the two is the potential
                // to the bit. A NaN compares false and takes the long way.
                (Some(e), None) => {
                    let mut more = 0.0;
                    if let Some((b, share)) = blend {
                        more += share * blend_scratch.borrow_mut().get(b, v);
                    }
                    let potential = scratch.borrow_mut().get(&e.potentials, v) / e.divide + more;
                    if k >= 0.0 && line_at_most(at, target, cos_target) as f32 * k <= potential {
                        potential
                    } else {
                        (haversine(at, target) as f32 * k).max(potential)
                    }
                }
                (Some(e1), Some(e2)) if need_per_m => {
                    let metres = haversine(at, target);
                    let rem_m = (metres - last_m).max(0.0) as f32;
                    let b1 = scratch.borrow_mut().get(&e1.potentials, v) / e1.divide + e1.per_m * rem_m;
                    let b2 = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide + e2.per_m * rem_m;
                    (metres as f32 * k).max(b1.max(b2))
                }
                (Some(e1), Some(e2)) => {
                    let b1 = scratch.borrow_mut().get(&e1.potentials, v) / e1.divide;
                    let b2 = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide;
                    let potential = b1.max(b2);
                    if k >= 0.0 && line_at_most(at, target, cos_target) as f32 * k <= potential {
                        potential
                    } else {
                        (haversine(at, target) as f32 * k).max(potential)
                    }
                }
                (None, Some(e2)) if e2.per_m > 0.0 => {
                    let metres = haversine(at, target);
                    let rem_m = (metres - last_m).max(0.0) as f32;
                    (metres as f32 * k).max(blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide + e2.per_m * rem_m)
                }
                (None, Some(e2)) => {
                    let potential = blend_scratch.borrow_mut().get(&e2.potentials, v) / e2.divide;
                    if k >= 0.0 && line_at_most(at, target, cos_target) as f32 * k <= potential {
                        potential
                    } else {
                        (haversine(at, target) as f32 * k).max(potential)
                    }
                }
                (None, None) => haversine(at, target) as f32 * k,
            }
        };
        // On a long leg without a hierarchy potential, the straight-line bound
        // is inflated (weighted A*): search settles far fewer junctions. A city
        // trip or hierarchy-guided leg stays exact.
        let hw = if pot.is_some() || tt_active_init || haversine(src.point, target) < f64::from(m.p.long_leg_m) {
            1.0
        } else {
            m.p.long_leg_weight
        };
        // Past pass-by points: at a stage with points still ahead, the
        // way on must pass them too, so the greater of the two bounds holds.
        if M::STAGED {
            machine.prepare(g, dst, k, &h, active_pot.or(active_secondary));
        }
        let h = |v: u32, s: M::S| {
            let raw = h(v);
            let raw = if M::STAGED { raw.max(machine.bound(s, g, v, k)) } else { raw };
            raw * LOWER_BOUND_SCALE * hw
        };
        let h_de = |physical: u32, v: u32, s: M::S| {
            if tt_active.get()
                && let Some(ref ts) = tt_src
            {
                return tt_pot.borrow_mut().get_in(ts, g, v, physical) * potential_tt::TT_LOWER_BOUND_SCALE * hw;
            }
            h(v, s)
        };
        // A direction is reopened whenever a cheaper way into it turns up.
        // Potential bounds are admissible but not consistent (they're rounded,
        // and leave out turns), and settling each direction once would then
        // break the guarantee that the route costs at most hw times the best
        // (stopping early could return 18 against a best of 10 at weight 1.2).
        let mut best = INF;
        let mut best_end: Option<(u32, M::S, u32)> = None;
        let target_sides = if SIDES {
            [
                sides::snap_sides(g, dst, dst.original.unwrap_or(dst.point), tf),
                sides::snap_sides(g, dst, dst.original.unwrap_or(dst.point), tb),
            ]
        } else {
            [Vec::new(), Vec::new()]
        };
        // The share of the start's stretch each seed rides, and of the
        // stretch a trip on one stretch rides, as `Snap::frac` counts.
        let seeded = |de: u32| if de == sf { (src.frac, 1.0) } else { (0.0, src.frac) };
        let passed_along = |de: u32| {
            let (lo, hi) = if de == sf { (src.frac, dst.frac) } else { (dst.frac, src.frac) };
            machine.done(machine.after(start, de, lo, hi))
        };
        let zero_src = |de: u32| src.dir.is_some() && ((de == sf && src.frac >= 1.0 - 1e-9) || (de == sb && src.frac <= 1e-9));
        let zero_dst = |arc: u32| dst.dir.is_some() && ((arc == tf && dst.frac <= 1e-9) || (arc == tb && dst.frac >= 1.0 - 1e-9));
        // Past pass-by points, a route never turns back onto the
        // stretch it came along, nor rides a direction they ban.
        let barred = |from: u32, arc: u32| M::STAGED && (arc == from ^ 1 || !machine.allows(arc));
        if SIDES {
            for (de, share) in [(sf, 1.0 - src.frac), (sb, src.frac)] {
                if !m.usable(de) || !src.allows(de) || (M::STAGED && !machine.allows(de)) {
                    continue;
                }
                let (lo, hi) = seeded(de);
                let stage = machine.after(start, de, lo, hi);
                for side in sides::snap_sides(g, src, src.original.unwrap_or(src.point), de) {
                    let id = sides::id(g, de, side);
                    let w = weight(de) * sides::factor(m, de, side);
                    if es == et
                        && dst.allows(de)
                        && ((de == sf && dst.frac >= src.frac) || (de == sb && dst.frac <= src.frac))
                        && target_sides[(de & 1) as usize].contains(&side)
                        && passed_along(de)
                    {
                        let d = portion(w, (dst.frac - src.frac).abs());
                        if d < best {
                            best = d;
                            best_end = Some((NONE, start, id));
                        }
                    }
                    let d = portion(w, share);
                    labels.put(id, stage, d, NONE, start);
                    push(heap, entry(d + h(g.head(de), stage), d, id, stage));
                }
            }
        } else {
            let allowed = |de: u32| !M::STAGED || machine.allows(de);
            if es == et {
                if dst.frac >= src.frac && m.usable(sf) && src.allows(sf) && dst.allows(sf) && allowed(sf) && passed_along(sf) {
                    best = portion(weight(sf), dst.frac - src.frac);
                    best_end = Some((NONE, start, sf));
                }
                if dst.frac <= src.frac && m.usable(sb) && src.allows(sb) && dst.allows(sb) && allowed(sb) && passed_along(sb) {
                    let c = portion(weight(sb), src.frac - dst.frac);
                    if c < best {
                        best = c;
                        best_end = Some((NONE, start, sb));
                    }
                }
            }
            for (de, share) in [(sf, 1.0 - src.frac), (sb, src.frac)] {
                if m.usable(de) && src.allows(de) && allowed(de) {
                    let (lo, hi) = seeded(de);
                    let stage = machine.after(start, de, lo, hi);
                    let d = portion(weight(de), share);
                    labels.put(de, stage, d, NONE, start);
                    push(heap, entry(d + h_de(de, g.head(de), stage), d, de, stage));
                }
            }
        }
        // The share of the finish's stretch a way onto it rides.
        let finishing = |arc: u32| if arc & 1 == 0 { (0.0, dst.frac) } else { (dst.frac, 1.0) };
        let mut settled = 0usize;
        let nonnegative_turns = m.nonnegative_turns();
        let mut turns = std::mem::take(&mut self.turns);
        let control = self.control.clone();
        let mut work = control.batch();
        while let Some((_, item)) = heap.pop() {
            let (key, d, de, stage) = M::S::parts(item);
            if self.control.is_cancelled() {
                self.stopped = Some(SearchStopped::Cancelled);
                self.turns = turns;
                return None;
            }
            if key >= best {
                break;
            }
            if key >= widen_at {
                // Every key popped so far was under any a cut-off estimate
                // gave, so the search has gone just as it would have with the
                // whole potential: worked out in full now, every entry's key
                // with it, it goes on as that one would.
                if key >= widen_1 {
                    widen_1 = INF;
                    if let (Some(e), Some(seeds)) = (active_pot, &seeds) {
                        scratch.borrow_mut().prepare(&e.potentials, seeds);
                    }
                }
                if key >= widen_2 {
                    widen_2 = INF;
                    if let (Some(e2), Some(seeds)) = (active_secondary, &seeds) {
                        blend_scratch.borrow_mut().prepare(&e2.potentials, seeds);
                    }
                }
                if key >= widen_d {
                    widen_d = INF;
                    if let Some(dp) = active_dist {
                        dist_q.borrow_mut().prepare(&dp.potentials, &d_seeds);
                    }
                }
                if key >= widen_tt {
                    widen_tt = INF;
                    if tt_active.get()
                        && let Some(ref ts) = tt_src
                        && !tt_pot.borrow_mut().prepare_unbounded(ts, g, et, tt_dst_seeds, &self.control)
                    {
                        if self.control.is_cancelled() {
                            self.stopped = Some(SearchStopped::Cancelled);
                            self.turns = turns;
                            return None;
                        }
                        tt_active.set(false);
                    }
                }
                widen_at = widen_1.min(widen_2).min(widen_d).min(widen_tt);
                push(heap, item);
                heap.rekey(|_, item| {
                    let (_, d, de, stage) = M::S::parts(item);
                    let physical = if SIDES { sides::decode(g, de).0 } else { via.physical::<VIA>(de) };
                    let key = d + h_de(physical, g.head(physical), stage);
                    (key, entry(key, d, de, stage))
                });
                continue;
            }
            if d > labels.cost(de, stage) {
                continue; // a stale entry
            }
            let (physical, side) = if SIDES {
                sides::decode(g, de)
            } else {
                (via.physical::<VIA>(de), sides::UNSIDED)
            };
            let v = g.head(physical);
            if let Some(reason) = work.settle(settled) {
                self.stopped = Some(reason);
                self.gave_up = reason == SearchStopped::Exhausted;
                self.turns = turns;
                return None;
            }
            #[cfg(feature = "lazy-profile")]
            lazy_profile::settle(de);
            settled += 1;
            self.settled = settled;
            if M::STAGED {
                self.stages_reached = self.stages_reached.max(stage.index());
            }
            // Forbid immediate phantom U-turns out of a zero-length heading-constrained seed
            // (or into a zero-length heading-constrained finish) at an exact junction.
            let at_zero_src = zero_src(physical) && labels.parent(de, stage).0 == NONE;
            let phantom_uturn = |arc: u32| at_zero_src && arc == physical ^ 1;
            let bad_dst_uturn = |arc: u32| zero_dst(arc) && arc == physical ^ 1;
            if SIDES {
                let arcs = g.out_arcs(v);
                let ring = if arcs.iter().any(|&a| sides::sided(g, a)) {
                    Some(self.rings.at(g, m, v))
                } else {
                    None
                };
                if ring.is_none() {
                    m.turns_from(physical, &mut turns);
                }
                let i = arcs.iter().position(|&a| a == physical ^ 1).unwrap();
                for (j, &arc) in arcs.iter().enumerate() {
                    if barred(physical, arc) || phantom_uturn(arc) {
                        continue;
                    }
                    let w = weight(arc);
                    if !w.is_finite() {
                        continue;
                    }
                    let next_stage = machine.after(stage, arc, 0.0, 1.0);
                    for &os in sides::choices(g, arc) {
                        let t = ring.map_or_else(|| turns[j], |r| r.turn(g, m, sides::ArmMove::new(physical, side, arc, os), i, j));
                        if !t.is_finite() {
                            continue;
                        }
                        let w = w * sides::factor(m, arc, os);
                        let next = sides::id(g, arc, os);
                        if arc >> 1 == et && dst.allows(arc) && !bad_dst_uturn(arc) && target_sides[(arc & 1) as usize].contains(&os) && {
                            let (lo, hi) = finishing(arc);
                            machine.done(machine.after(stage, arc, lo, hi))
                        } {
                            let c = d + t + portion(w, if arc & 1 == 0 { dst.frac } else { 1.0 - dst.frac });
                            if c < best {
                                best = c;
                                best_end = Some((de, stage, next));
                            }
                        }
                        let nd = d + t + w;
                        if nd < labels.cost(next, next_stage) {
                            labels.put(next, next_stage, nd, de, stage);
                            push(heap, entry(nd + h(g.head(arc), next_stage), nd, next, next_stage));
                        }
                    }
                }
            } else {
                // Finishing from here, onto the last stretch: past every
                // pass-by point.
                let finishes = |arc: u32| {
                    let (lo, hi) = finishing(arc);
                    !barred(physical, arc) && !phantom_uturn(arc) && !bad_dst_uturn(arc) && machine.done(machine.after(stage, arc, lo, hi))
                };
                if v == enter_f && wf.is_finite() && dst.allows(tf) && via.next_state::<VIA>(de, tf) != NONE && finishes(tf) {
                    let c = d + m.turn(physical, tf) + portion(wf, dst.frac);
                    if c < best {
                        best = c;
                        best_end = Some((de, stage, tf));
                    }
                }
                if v == enter_b && wb.is_finite() && dst.allows(tb) && via.next_state::<VIA>(de, tb) != NONE && finishes(tb) {
                    let c = d + m.turn(physical, tb) + portion(wb, 1.0 - dst.frac);
                    if c < best {
                        best = c;
                        best_end = Some((de, stage, tb));
                    }
                }
                // Finish checks above use the partial target stretch. Only
                // full-stretch relaxations may be ruled out by d + w here:
                // with nonnegative turns, (d + t) + w cannot improve it.
                // Via overrides have separate state labels; keep their old
                // path rather than compare them to an ordinary arc's label.
                let via_turns = if VIA { via.turns_at(de, v) } else { &[] };
                // Each departure's weight, and its label where the filter
                // read it, asked once here and handed to `relax` (junctions
                // of more than 16 arms ask again there).
                let mut seen = [(0.0f32, f32::NAN); 16];
                m.turns_from_allowed(physical, &mut turns, |i, arc| {
                    let w = weight(arc);
                    let ok = w.is_finite() && !barred(physical, arc) && !phantom_uturn(arc) && {
                        if !nonnegative_turns || !via_turns.is_empty() {
                            true
                        } else {
                            let label = labels.cost(arc, machine.after(stage, arc, 0.0, 1.0));
                            if let Some(s) = seen.get_mut(i) {
                                s.1 = label;
                            }
                            d + w < label
                        }
                    };
                    if let Some(s) = seen.get_mut(i) {
                        s.0 = w;
                    }
                    ok
                });
                let mut relax = |i: usize, arc, next, t: f32| {
                    // The turn first: a departure priced out needs no weight.
                    if !t.is_finite() {
                        return;
                    }
                    // A finite turn was allowed, so its weight was asked.
                    let (w, label) = seen.get(i).map_or_else(|| (weight(arc), f32::NAN), |&s| s);
                    if !w.is_finite() {
                        return;
                    }
                    let nd = d + t + w;
                    let next_stage = machine.after(stage, arc, 0.0, 1.0);
                    // No label kept is NaN (or another direction's): read it.
                    let label = if next == arc && !label.is_nan() {
                        label
                    } else {
                        labels.cost(next, next_stage)
                    };
                    if nd < label {
                        labels.put(next, next_stage, nd, de, stage);
                        push(heap, entry(nd + h_de(arc, g.head(arc), next_stage), nd, next, next_stage));
                    }
                };
                // Ordinary junctions keep their original inner loop. Resolve the
                // sparse override list once, only where a restriction can apply.
                if via_turns.is_empty() {
                    for (i, (&arc, &t)) in g.out_arcs(v).iter().zip(&turns).enumerate() {
                        relax(i, arc, arc, t);
                    }
                } else {
                    for (i, (&arc, &t)) in g.out_arcs(v).iter().zip(&turns).enumerate() {
                        let next = via_turns.binary_search_by_key(&arc, |r| r[1]).map_or(arc, |i| via_turns[i][2]);
                        if next != NONE {
                            relax(i, arc, next, t);
                        }
                    }
                }
            }
        }
        drop(work);
        self.turns = turns;
        let (last, last_stage, end) = best_end?;
        let (end_de, end_side) = if SIDES { sides::decode(g, end) } else { (end, sides::UNSIDED) };
        let mut chosen = if SIDES { vec![end_side] } else { Vec::new() };
        let mut des = vec![end_de];
        let (mut cur, mut cur_stage) = (last, last_stage);
        while cur != NONE {
            if SIDES {
                let (arc, side) = sides::decode(g, cur);
                des.push(arc);
                chosen.push(side);
            } else {
                des.push(via.physical::<VIA>(cur));
            }
            (cur, cur_stage) = labels.parent(cur, cur_stage);
        }
        des.reverse();
        chosen.reverse();
        Some(Found {
            sides: chosen,
            weight: best,
            des,
            same_edge: last == NONE,
            settled,
        })
    }
}

/// One-to-many from a point, or many-to-one into it: the cost, length and
/// riding time to (or from) every direction within `limit` weight. For "how much
/// detour does each candidate stop add" in two searches, not one per stop.
pub type Tree = TreeSearch<false>;

/// A tree whose states retain the winning seed.
pub type SeedTree = TreeSearch<true>;

/// A snapped origin (or destination), with accumulated model cost and real seconds.
#[derive(Clone, Copy, Debug)]
pub struct Seed {
    pub snap: Snap,
    pub cost: f32,
    pub seconds: f32,
    pub label: u32,
}

impl Seed {
    fn zero(snap: Snap) -> Self {
        Self {
            snap,
            cost: 0.0,
            seconds: 0.0,
            label: 0,
        }
    }
}

struct SeedData {
    // Seed index and whether this is its initial partial stretch.
    labels: Pages<(u32, bool)>,
    seeds: Vec<Seed>,
}

type MetaPage = [(f32, f32); PAGE];

/// Split per-direction tree state: hot `cost` (16 KiB/page, stamped per search)
/// separate from warm `(metres, seconds)` pages (32 KiB/page, never refilled on
/// search reset because only slots with finite current-search `cost` are read).
struct TreeState {
    cost: Pages<f32>,
    meta: Vec<Option<Box<MetaPage>>>,
    meta_held: usize,
}

impl TreeState {
    fn new(n: usize) -> Self {
        let n_pages = n.div_ceil(PAGE);
        TreeState {
            cost: Pages::new(n, INF),
            meta: (0..n_pages).map(|_| None).collect(),
            meta_held: 0,
        }
    }

    fn ensure(&mut self, n: usize) {
        self.cost.ensure(n);
        let n_pages = n.div_ceil(PAGE);
        if n_pages > self.meta.len() {
            self.meta.resize_with(n_pages, || None);
        }
    }

    fn reset(&mut self) {
        if self.bytes() > MAX_BYTES_KEPT {
            self.release();
        }
        self.cost.reset();
    }

    fn release(&mut self) {
        self.cost.release();
        self.meta.iter_mut().for_each(|s| *s = None);
        self.meta_held = 0;
    }

    fn bytes(&self) -> usize {
        self.cost.bytes() + self.meta_held * PAGE * std::mem::size_of::<(f32, f32)>()
    }

    #[inline(always)]
    fn cost(&self, de: u32) -> f32 {
        self.cost.get(de)
    }

    /// `(metres, seconds)` for a direction known to have finite `cost` in this search.
    #[inline(always)]
    fn meta_of(&self, de: u32) -> (f32, f32) {
        let p = (de >> PAGE_BITS) as usize;
        self.meta[p].as_deref().unwrap()[de as usize & (PAGE - 1)]
    }

    #[inline(always)]
    fn get(&self, de: u32) -> (f32, f32, f32) {
        let c = self.cost.get(de);
        if c < INF {
            let (l, t) = self.meta_of(de);
            (c, l, t)
        } else {
            (INF, 0.0, 0.0)
        }
    }

    #[inline(always)]
    fn set(&mut self, de: u32, (c, l, t): (f32, f32, f32)) {
        self.cost.set(de, c);
        let p = (de >> PAGE_BITS) as usize;
        let off = de as usize & (PAGE - 1);
        if let Some(page) = &mut self.meta[p] {
            page[off] = (l, t);
        } else {
            self.meta_page(p)[off] = (l, t);
        }
    }

    #[cold]
    #[inline(never)]
    fn meta_page(&mut self, p: usize) -> &mut MetaPage {
        self.meta_held += 1;
        let page: Box<MetaPage> = vec![(0.0, 0.0); PAGE].into_boxed_slice().try_into().expect("a page's length");
        self.meta[p].insert(page)
    }

    fn reached(&self) -> impl Iterator<Item = (u32, (f32, f32, f32))> + '_ {
        let cur = self.cost.cur;
        self.cost.slots.iter().enumerate().filter(move |(_, s)| s.stamp == cur).flat_map(move |(p, s)| {
            let cpage = s.data.as_deref().unwrap();
            let mpage = self.meta[p].as_deref();
            cpage.iter().enumerate().filter_map(move |(i, &c)| {
                if c < INF {
                    let (l, t) = mpage.unwrap()[i];
                    Some((((p << PAGE_BITS) | i) as u32, (c, l, t)))
                } else {
                    None
                }
            })
        })
    }
}

/// Fast non-cryptographic hasher for bounded `u32 -> u32` tree parent tables
/// (avoids allocating a full graph-sized `Pages<u32>` directory per request).
#[derive(Default, Clone, Copy)]
struct ParentHasher(u64);

impl std::hash::Hasher for ParentHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

type ParentMap = std::collections::HashMap<u32, u32, std::hash::BuildHasherDefault<ParentHasher>>;

/// Shared implementation; LABELS removes label work from ordinary trees.
pub struct TreeSearch<const LABELS: bool> {
    seeds: Option<Box<SeedData>>,
    /// (cost, metres, seconds) per direction, split into hot cost + warm meta pages.
    state: TreeState,
    turns: Vec<f32>,
    rings: sides::Rings,
    /// Each street's weight and seconds, worked out once a search.
    pairs: weights::Pairs,
    /// Reusable queue for searches on this tree.
    heap: Oct<u32>,
    pub settled: usize,
    pub control: SearchControl,
    stopped: Option<SearchStopped>,
    /// A reach search paused before its own end (`forward_time_reach`), for `resume`.
    paused: Option<Paused>,
    /// Saved pre-prune frontier of a resumable `forward_within` / `backward_within`
    /// search, for `widen_within`.
    within_resume: Option<Box<WithinResume>>,
    /// The least cost the last search left queued: everything cheaper is final.
    frontier: f32,
    /// Optional ends-only car areas override for the next tree search.
    car_ends: Option<crate::car::Ends>,
    /// Ends-only car areas active for the current tree search (public-only when empty).
    active_car_ends: crate::car::Ends,
    /// Whether the last tree search ran backward into a target (`backward_*`).
    backward: bool,
    /// Optional lazily allocated potential scratch for `forward_to` / `backward_from`.
    tree_pot: Option<Box<TreePotentials>>,
    /// Optional parent state per settled search state (allocated only for
    /// `forward_to_parents` / `backward_from_parents` as a sparse hash map so
    /// continental graphs incur zero graph-sized directory churn; released on `trim()`).
    parents: Option<ParentMap>,
    /// Requests parent recording on the next `forward_with` / `backward_with` call.
    want_parents: bool,
    /// Zero-length heading-constrained seed `(de, seeded_len_m)` whose immediate U-turn is forbidden.
    zero_seed: Option<(u32, f32)>,
}

/// Admissible hierarchy-potential lower bound for `TreeSearch::forward_to` /
/// `TreeSearch::backward_from`, using `prepare_bounded_to` / `prepare_reverse_bounded_to`
/// capped strictly above the trip's cost `limit` so high-cost regions stop
/// climbing the elimination tree early.
struct TreePotentials {
    primary: potential::Query,
    aux: potential::Query,
    dist: potential::Query,
    rev: bool,
    target: [f64; 2],
    cos_target: f64,
    last_m: f64,
    min_last_m: f32,
    k: f32,
    primary_est: Option<crate::hierarchy::Estimate>,
    secondary_est: Option<crate::hierarchy::Estimate>,
    blend: Option<(std::sync::Arc<crate::hierarchy::customize::Potentials>, f32)>,
    dist_pot: Option<std::sync::Arc<crate::hierarchy::distance::DistancePotentials>>,
}

impl Default for TreePotentials {
    fn default() -> Self {
        Self {
            primary: potential::Query::default(),
            aux: potential::Query::default(),
            dist: potential::Query::default(),
            rev: false,
            target: [0.0, 0.0],
            cos_target: 1.0,
            last_m: 0.0,
            min_last_m: 0.0,
            k: 0.0,
            primary_est: None,
            secondary_est: None,
            blend: None,
            dist_pot: None,
        }
    }
}

#[inline]
fn pot_cutoff(limit: f32, divide: f32) -> f32 {
    if !limit.is_finite() {
        return INF;
    }
    let c = f64::from(limit.max(0.0)) / f64::from(LOWER_BOUND_SCALE) * f64::from(divide) * 1.01 + f64::from(divide);
    if c.is_finite() { (c as f32).max(1.0) } else { INF }
}

impl TreePotentials {
    fn bytes(&self) -> usize {
        self.primary.bytes() + self.aux.bytes() + self.dist.bytes()
    }

    fn prepare(&mut self, g: &Graph, m: &Metric, target: &Snap, limit: f32, rev: bool) -> bool {
        let bounded = m.bounded_by_potential();
        let pot = if bounded { m.potential.as_ref() } else { None };
        let dist_pot = if bounded && m.nonnegative_turns() {
            m.dist_potential.as_deref().filter(|d| d.admits_metric(m))
        } else {
            None
        };
        if pot.is_none() && dist_pot.is_none() {
            self.primary_est = None;
            self.secondary_est = None;
            self.blend = None;
            self.dist_pot = None;
            return false;
        }
        let et = target.edge;
        let (tf, tb) = (et * 2, et * 2 + 1);
        let he_t = g.hot_edge(et as usize);
        let partial = |de, share| if m.usable(de) { portion(m.weight(de), share) } else { INF };
        let (seeds, d_seeds, uf, ub, sf_share, sb_share) = if rev {
            let (uf, ub) = (m.usable(tf) && target.allows(tf), m.usable(tb) && target.allows(tb));
            (
                [
                    (he_t.to, if uf { partial(tf, 1.0 - target.frac) } else { INF }),
                    (he_t.from, if ub { partial(tb, target.frac) } else { INF }),
                ],
                [(he_t.to, if uf { 0.0f32 } else { INF }), (he_t.from, if ub { 0.0f32 } else { INF })],
                uf,
                ub,
                (1.0 - target.frac).clamp(0.0, 1.0),
                target.frac.clamp(0.0, 1.0),
            )
        } else {
            let (uf, ub) = (m.usable(tf) && target.allows(tf), m.usable(tb) && target.allows(tb));
            (
                [
                    (he_t.from, if uf { partial(tf, target.frac) } else { INF }),
                    (he_t.to, if ub { partial(tb, 1.0 - target.frac) } else { INF }),
                ],
                [(he_t.from, if uf { 0.0f32 } else { INF }), (he_t.to, if ub { 0.0f32 } else { INF })],
                uf,
                ub,
                target.frac.clamp(0.0, 1.0),
                (1.0 - target.frac).clamp(0.0, 1.0),
            )
        };
        self.rev = rev;
        self.target = target.point;
        self.cos_target = target.point[1].to_radians().cos();
        self.last_m = f64::from(he_t.len);
        self.k = m.min_per_m;

        let blend = pot.and_then(|e| e.blend.clone());
        let secondary = if blend.is_none() {
            pot.and_then(|_| m.secondary_potential.as_ref().filter(|e| e.blend.is_none()).cloned())
        } else {
            None
        };
        self.primary_est = pot.cloned();
        self.blend = blend.clone();
        self.secondary_est = secondary.clone();

        if let Some(e) = &self.primary_est {
            let cutoff = pot_cutoff(limit, e.divide);
            if rev {
                self.primary.prepare_reverse_bounded_to(&e.potentials, &seeds, cutoff);
            } else {
                self.primary.prepare_bounded_to(&e.potentials, &seeds, cutoff);
            }
            if let Some((b, share)) = &blend {
                let b_cut = pot_cutoff(limit, 1.0 / *share);
                if rev {
                    self.aux.prepare_reverse_bounded_to(b, &seeds, b_cut);
                } else {
                    self.aux.prepare_bounded_to(b, &seeds, b_cut);
                }
            } else if let Some(e2) = &secondary {
                let s_cut = pot_cutoff(limit, e2.divide);
                if rev {
                    self.aux.prepare_reverse_bounded_to(&e2.potentials, &seeds, s_cut);
                } else {
                    self.aux.prepare_bounded_to(&e2.potentials, &seeds, s_cut);
                }
            }
        }

        let need_per_m = self.primary_est.as_ref().is_some_and(|e| e.per_m > 0.0) || self.secondary_est.as_ref().is_some_and(|e2| e2.per_m > 0.0);
        let dist_eligible = dist_pot.is_some()
            && blend.is_none()
            && (self.k > 0.0 || need_per_m)
            && match (&self.primary_est, &self.secondary_est) {
                (None, None) => true,
                (Some(e), None) => e.divide > 1.05 || e.per_m > 0.0,
                (Some(e1), Some(e2)) => e1.divide > 1.05 || e1.per_m > 0.0 || e2.divide > 1.05 || e2.per_m > 0.0,
                (None, Some(_)) => true,
            };
        if dist_eligible && let Some(dp) = dist_pot {
            self.min_last_m = match (uf, ub) {
                (true, true) => crate::hierarchy::customize::f32_down(self.last_m * sf_share.min(sb_share)),
                (true, false) => crate::hierarchy::customize::f32_down(self.last_m * sf_share),
                (false, true) => crate::hierarchy::customize::f32_down(self.last_m * sb_share),
                (false, false) => INF,
            };
            let d_cut = if self.k > 0.0 { pot_cutoff(limit, 1.0 / self.k) } else { INF };
            if rev {
                self.dist.prepare_reverse_bounded_to(&dp.potentials, &d_seeds, d_cut);
            } else {
                self.dist.prepare_bounded_to(&dp.potentials, &d_seeds, d_cut);
            }
            self.dist_pot = Some(m.dist_potential.as_ref().unwrap().clone());
        } else {
            self.min_last_m = 0.0;
            self.dist_pot = None;
        }
        true
    }

    #[inline]
    fn get_q(q: &mut potential::Query, p: &crate::hierarchy::customize::Potentials, v: u32, rev: bool) -> f32 {
        if rev { q.get_reverse(p, v) } else { q.get(p, v) }
    }

    #[inline]
    fn bound(&mut self, g: &Graph, v: u32) -> f32 {
        let rev = self.rev;
        let k = self.k;
        let raw = if let Some(dp) = &self.dist_pot {
            let d_ends = Self::get_q(&mut self.dist, &dp.potentials, v, rev);
            if !d_ends.is_finite() {
                return INF;
            }
            let dist_k = (d_ends + self.min_last_m) * k;
            match (&self.primary_est, &self.secondary_est) {
                (Some(e1), Some(e2)) => {
                    let b1 = Self::get_q(&mut self.primary, &e1.potentials, v, rev) / e1.divide + e1.per_m * d_ends;
                    let b2 = Self::get_q(&mut self.aux, &e2.potentials, v, rev) / e2.divide + e2.per_m * d_ends;
                    dist_k.max(b1.max(b2))
                }
                (Some(e), None) => {
                    let b1 = Self::get_q(&mut self.primary, &e.potentials, v, rev) / e.divide + e.per_m * d_ends;
                    dist_k.max(b1)
                }
                (None, Some(e2)) => {
                    let b2 = Self::get_q(&mut self.aux, &e2.potentials, v, rev) / e2.divide + e2.per_m * d_ends;
                    dist_k.max(b2)
                }
                (None, None) => dist_k,
            }
        } else {
            let at = g.coord(v);
            match (&self.primary_est, &self.secondary_est) {
                (Some(e), None) if e.per_m > 0.0 => {
                    let metres = haversine(at, self.target);
                    let mut more = e.per_m * (metres - self.last_m).max(0.0) as f32;
                    if let Some((b, share)) = &self.blend {
                        more += *share * Self::get_q(&mut self.aux, b, v, rev);
                    }
                    (metres as f32 * k).max(Self::get_q(&mut self.primary, &e.potentials, v, rev) / e.divide + more)
                }
                (Some(e), None) => {
                    let mut more = 0.0;
                    if let Some((b, share)) = &self.blend {
                        more += *share * Self::get_q(&mut self.aux, b, v, rev);
                    }
                    let pot = Self::get_q(&mut self.primary, &e.potentials, v, rev) / e.divide + more;
                    if k >= 0.0 && line_at_most(at, self.target, self.cos_target) as f32 * k <= pot {
                        pot
                    } else {
                        (haversine(at, self.target) as f32 * k).max(pot)
                    }
                }
                (Some(e1), Some(e2)) if e1.per_m > 0.0 || e2.per_m > 0.0 => {
                    let metres = haversine(at, self.target);
                    let rem_m = (metres - self.last_m).max(0.0) as f32;
                    let b1 = Self::get_q(&mut self.primary, &e1.potentials, v, rev) / e1.divide + e1.per_m * rem_m;
                    let b2 = Self::get_q(&mut self.aux, &e2.potentials, v, rev) / e2.divide + e2.per_m * rem_m;
                    (metres as f32 * k).max(b1.max(b2))
                }
                (Some(e1), Some(e2)) => {
                    let b1 = Self::get_q(&mut self.primary, &e1.potentials, v, rev) / e1.divide;
                    let b2 = Self::get_q(&mut self.aux, &e2.potentials, v, rev) / e2.divide;
                    let pot = b1.max(b2);
                    if k >= 0.0 && line_at_most(at, self.target, self.cos_target) as f32 * k <= pot {
                        pot
                    } else {
                        (haversine(at, self.target) as f32 * k).max(pot)
                    }
                }
                (None, Some(e2)) => (haversine(at, self.target) as f32 * k).max(Self::get_q(&mut self.aux, &e2.potentials, v, rev) / e2.divide),
                (None, None) => haversine(at, self.target) as f32 * k,
            }
        };
        raw * LOWER_BOUND_SCALE
    }
}

#[inline(always)]
fn trip_within(g: &Graph, m: &Metric, pot: &mut Option<&mut TreePotentials>, v: u32, goal: [f64; 2], nd: f32, limit: f32) -> bool {
    let h = match pot {
        Some(p) => p.bound(g, v),
        None => haversine(g.coord(v), goal) as f32 * m.min_per_m * LOWER_BOUND_SCALE,
    };
    nd + h <= limit
}

#[derive(Clone, Copy)]
enum ForwardBound {
    Trip { goal: [f64; 2], cost: f32 },
    Time(f32),
}

/// What a paused time-bounded search needs to go on exactly as if it hadn't stopped.
struct Paused {
    /// (cost, state).
    heap: Oct<u32>,
    limit: f32,
    bound: ForwardBound,
    pending: Option<HashSet<u32>>,
    /// A cost to stop at as well (`forward_time_capped` / `backward_time_capped`):
    /// `factor` times the cost at which as many settled directions are past the
    /// time bound as within it, once they are; and a number of directions settled.
    cap: Cap,
    /// `true` for forward searches, `false` for backward searches.
    forward: bool,
}

/// How far past its time bound a `forward_within` or `backward_within`
/// search still goes on: far enough that a stop the rider's cheapest route
/// reaches a little too late is known to be late, rather than reached by a
/// pricier route just in time that the routed way wouldn't take.
/// At 1.0, 2 of the 54 pilot trips' options changed (one left 2 minutes
/// sooner for the same train); at 1.1 none, for a fifth more work.
const WITHIN_SLACK: f32 = 1.1;

#[derive(Clone, Copy)]
struct Cap {
    factor: f32,
    at: f32,
    /// Directions settled within the time bound, and past it.
    within: u32,
    past: u32,
    /// The search stops here too, whatever it costs: at this many settled.
    budget: usize,
    /// Go on from no direction whose end is past this many times the time
    /// bound (`forward_within`, `backward_within`; infinite otherwise).
    prune: f32,
}

impl Cap {
    const NONE: Cap = Cap::new(INF, usize::MAX);

    const fn new(factor: f32, budget: usize) -> Cap {
        Cap {
            factor,
            at: INF,
            within: 0,
            past: 0,
            budget,
            prune: INF,
        }
    }

    /// No cost cap, no going on well past the time bound, and at most `budget` settled.
    const fn within(budget: usize) -> Cap {
        Cap {
            prune: WITHIN_SLACK,
            ..Cap::new(INF, budget)
        }
    }
}

/// Reach's early stop: the points that could be in time ("near"), and which
/// of them may still change. Once none may, the search pauses.
struct Early {
    /// Search states of the near points' streets not yet settled.
    pending: HashSet<u32>,
    /// Near points whose answer isn't final yet.
    open: Vec<Snap>,
    /// Final answers can be read from cost only when no turn costs less than nothing.
    finality: bool,
    /// Pops until the next look at `open`, and between looks.
    countdown: usize,
    interval: usize,
    /// The start's stretch, whose seeded directions have no entry.
    start: u32,
}

/// How often a reach that can pause looks at which of its points are final:
/// after 16 pops, then twice as long each time, up to 512 pops or 32 per point
/// still open. Small searches stop within a few pops of their last point, and
/// large ones spend about one point's look per 32 pops.
const FINAL_CHECK_FIRST: usize = 16;
const FINAL_CHECK_PER_POINT: usize = 32;
const FINAL_CHECK_MIN: usize = 512;

/// How much of a street fits before time runs out; zero-length connectors fit.
fn time_share(seconds: f32, remaining: f32) -> f32 {
    if seconds > 0.0 { (remaining / seconds).min(1.0) } else { 1.0 }
}

/// A Phase-1 arc (or seed) crossing the current time bound whose `time_share`
/// can grow when `widen_within` raises the time bound up to `max_seconds`.
#[derive(Clone, Copy)]
struct LimitArc {
    before: f32,
    w: f32,
    t_enter: f32,
    secs: f32,
}

/// Saved frontier of a resumable `forward_within` / `backward_within` search.
///
/// While every popped direction satisfies `t <= seconds * WITHIN_SLACK` (Phase 1),
/// exploration is bit-for-bit identical to any wider search. At the first
/// direction with `t > seconds * WITHIN_SLACK`, Phase 1's heap, `limit`, and
/// settled count are snapshotted, and subsequent Phase-2 `state` mutations are
/// logged in `phase2_undo`. On `widen_within`, Phase 2 is rolled back in reverse,
/// `limit` is recomputed from `limit_rim`, and Dijkstra continues identically to
/// a fresh search at the wider bound.
struct WithinResume {
    forward: bool,
    seconds: f32,
    max_seconds: f32,
    heap: Oct<u32>,
    first_pruned: Option<(f32, u32)>,
    limit: f32,
    settled: usize,
    limit_rim: Vec<LimitArc>,
    phase2_undo: Vec<(u32, f32, f32, f32)>,
}

impl WithinResume {
    fn bytes(&self) -> usize {
        self.heap.bytes()
            + self.limit_rim.capacity() * std::mem::size_of::<LimitArc>()
            + self.phase2_undo.capacity() * std::mem::size_of::<(u32, f32, f32, f32)>()
    }
}

struct WithinRun {
    max_seconds: f32,
    logical_settled: usize,
    first_pruned: Option<(f32, u32)>,
    limit_rim: Vec<LimitArc>,
}

struct WithinFinish {
    forward: bool,
    seconds: f32,
    max_seconds: f32,
    limit: f32,
    logical_settled: usize,
    in_phase2: bool,
    snap_heap: Option<Oct<u32>>,
    first_pruned: Option<(f32, u32)>,
    phase1_limit: f32,
    phase1_settled: usize,
    limit_rim: Vec<LimitArc>,
    phase2_undo: Vec<(u32, f32, f32, f32)>,
}

/// Bit-for-bit copy of a valid `Oct<u32>` without mutating its array order.
fn clone_oct(heap: &mut Oct<u32>) -> Oct<u32> {
    let mut copy = Oct::new();
    heap.rekey(|k, v| {
        copy.push(k, v);
        (k, v)
    });
    copy
}

#[inline(always)]
fn set_tree_state<const RESUMABLE: bool>(state: &mut TreeState, in_phase2: bool, undo: &mut Vec<(u32, f32, f32, f32)>, id: u32, val: (f32, f32, f32)) {
    if RESUMABLE && in_phase2 {
        let (oc, ol, ot) = state.get(id);
        undo.push((id, oc, ol, ot));
    }
    state.set(id, val);
}

struct ForwardSpec {
    bound: ForwardBound,
    pending: Option<HashSet<u32>>,
    early: Option<Early>,
    cap: Cap,
    pot_target: Option<Snap>,
}

impl<const LABELS: bool> TreeSearch<LABELS> {
    pub fn new(g: &Graph) -> Self {
        Self {
            seeds: None,
            state: TreeState::new(g.n_edges() * 2 + g.via_states.len().max(g.car_via_states.len())),
            turns: Vec::new(),
            rings: sides::Rings::default(),
            pairs: weights::Pairs::default(),
            heap: Oct::new(),
            settled: 0,
            control: SearchControl::default(),
            stopped: None,
            paused: None,
            within_resume: None,
            frontier: INF,
            car_ends: None,
            active_car_ends: crate::car::Ends::empty(),
            backward: false,
            tree_pot: None,
            parents: None,
            want_parents: false,
            zero_seed: None,
        }
    }

    /// Whether the last tree search ran backward into a target (`backward_*`).
    pub fn is_backward(&self) -> bool {
        self.backward
    }

    /// Sets the ends-only car areas admitted by the next car tree search.
    /// Consumed when the search starts and cleared on `trim()`. Ignored for bike/walk.
    pub fn set_car_ends(&mut self, ends: crate::car::Ends) {
        self.car_ends = Some(ends);
    }

    /// The ends-only car areas active for the last tree search.
    pub(crate) fn active_car_ends(&self) -> &crate::car::Ends {
        &self.active_car_ends
    }

    fn take_car_ends(&mut self, m: &Metric, seeds: &[Seed], forward: bool) -> crate::car::Ends {
        let explicit = self.car_ends.take();
        if !m.is_car() {
            return crate::car::Ends::empty();
        }
        if let Some(ends) = explicit {
            return ends;
        }
        let Some(first) = seeds.first() else {
            return crate::car::Ends::empty();
        };
        if forward {
            crate::car::Ends::from(m, first.snap.edge)
        } else {
            crate::car::Ends::to(m, first.snap.edge)
        }
    }

    fn prepare_seeds(&mut self, g: &Graph, seeds: &[Seed]) {
        if LABELS {
            let n = (sides::offset(g) as usize + g.n_edges() * 2).max(g.n_edges() * 2 + g.via_states.len().max(g.car_via_states.len()));
            let data = self.seeds.get_or_insert_with(|| {
                Box::new(SeedData {
                    labels: Pages::new(n, (NONE, false)),
                    seeds: Vec::new(),
                })
            });
            data.labels.ensure(n);
            data.labels.reset();
            data.seeds.clear();
            data.seeds.extend_from_slice(seeds);
        }
    }

    #[inline]
    fn set_seed(&mut self, state: u32, seed: usize) {
        if LABELS {
            self.seeds.as_mut().unwrap().labels.set(state, (seed as u32, true));
        }
    }

    #[inline]
    fn copy_label(seeds: &mut Option<Box<SeedData>>, from: u32, to: u32) {
        if LABELS {
            let data = seeds.as_mut().unwrap();
            data.labels.set(to, (data.labels.get(from).0, false));
        }
    }

    /// Retained state and turn-buffer bytes (the tree's heap is request-local).
    pub fn bytes(&self) -> usize {
        (if LABELS {
            self.seeds
                .as_ref()
                .map_or(0, |s| s.labels.bytes() + s.seeds.capacity() * std::mem::size_of::<Seed>())
        } else {
            0
        }) + self.rings.bytes()
            + self.state.bytes()
            + self.pairs.bytes()
            + self.heap.bytes()
            + self.turns.capacity() * std::mem::size_of::<f32>()
            + self.tree_pot.as_ref().map_or(0, |p| p.bytes())
            + self.within_resume.as_ref().map_or(0, |r| r.bytes())
            + self.parents.as_ref().map_or(0, |p| p.capacity() * std::mem::size_of::<(u32, u32)>())
    }

    /// Discard oversized state after consuming the tree, before pooling it.
    /// Small city trees keep their pages for the next request.
    pub fn trim(&mut self) {
        self.car_ends = None;
        self.active_car_ends = crate::car::Ends::empty();
        self.parents = None;
        self.want_parents = false;
        self.zero_seed = None;
        if let Some(paused) = self.paused.take() {
            self.heap = paused.heap;
            self.heap.clear();
        }
        if let Some(resume) = self.within_resume.take() {
            if resume.heap.bytes() > self.heap.bytes() {
                self.heap = resume.heap;
            }
            self.heap.clear();
        }
        if self.bytes() > MAX_BYTES_KEPT {
            self.state.release();
            if LABELS {
                self.seeds = None;
            }
            self.rings = sides::Rings::default();
            self.pairs.release();
            self.heap.clear();
            self.heap.shrink_to_fit();
            self.turns.clear();
            self.turns.shrink_to_fit();
            self.tree_pot = None;
        }
    }

    /// Partial trees must never be presented as unavailable destinations.
    pub fn result(&self) -> Result<(), SearchStopped> {
        self.stopped.map_or(Ok(()), Err)
    }

    /// Every search state the last search gave a cost, with (cost, metres, seconds).
    pub fn reached(&self) -> impl Iterator<Item = (u32, (f32, f32, f32))> + '_ {
        self.state.reached()
    }

    /// Cost of `state` in the last tree search (`INF` if unreached).
    #[inline]
    pub fn state_cost(&self, state: u32) -> f32 {
        self.state.cost(state)
    }

    /// `(metres, seconds)` of `state` in the last tree search (`(0.0, 0.0)` if unreached).
    #[inline]
    pub fn state_meta(&self, state: u32) -> (f32, f32) {
        let (c, l, t) = self.state.get(state);
        if c < INF { (l, t) } else { (0.0, 0.0) }
    }

    /// Recorded parent state from `forward_to_parents` / `backward_from_parents`
    /// (`NONE` for seeds, unreached states, or when parents were not recorded).
    #[inline]
    pub fn parent(&self, state: u32) -> u32 {
        self.parents.as_ref().and_then(|p| p.get(&state).copied()).unwrap_or(NONE)
    }

    /// `forward_to`, recording each settled state's parent for path reconstruction
    /// and plateau alternative detection. Parent pages are released on `trim()`.
    pub fn forward_to_parents(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, limit: f32) {
        self.want_parents = true;
        self.forward_to(g, m, src, dst, limit);
    }

    /// `backward_from`, recording each settled state's successor (backward parent)
    /// for path reconstruction and plateau alternative detection. Parent pages
    /// are released on `trim()`.
    pub fn backward_from_parents(&mut self, g: &Graph, m: &Metric, dst: &Snap, src: &Snap, limit: f32) {
        self.want_parents = true;
        self.backward_from(g, m, dst, src, limit);
    }

    #[inline]
    fn get(&self, de: u32) -> f32 {
        self.state.cost(de)
    }

    #[inline]
    fn len(&self, de: u32) -> f32 {
        self.state.get(de).1
    }

    #[inline]
    fn time(&self, de: u32) -> f32 {
        self.state.get(de).2
    }

    /// Forward from `src`: the cost of reaching the end of each direction,
    /// within `limit` of a trip on to `goal`. Directions that couldn't be on
    /// such a trip, even in a straight line from there, aren't explored: the
    /// search covers an ellipse around the trip, not a circle.
    pub fn forward(&mut self, g: &Graph, m: &Metric, src: &Snap, goal: [f64; 2], limit: f32) {
        self.forward_bounded(
            g,
            m,
            src,
            ForwardSpec {
                bound: ForwardBound::Trip { goal, cost: limit },
                pending: None,
                early: None,
                cap: Cap::NONE,
                pot_target: None,
            },
        );
    }

    /// `forward`, pruned by `m`'s admissible hierarchy potentials toward `dst`
    /// whenever available (falling back to the straight-line bound otherwise).
    /// Every state that can lie on a `src -> stop -> dst` trip of cost `<= limit`
    /// is explored identically to `forward`.
    pub fn forward_to(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, limit: f32) {
        self.forward_bounded(
            g,
            m,
            src,
            ForwardSpec {
                bound: ForwardBound::Trip { goal: dst.point, cost: limit },
                pending: None,
                early: None,
                cap: Cap::NONE,
                pot_target: Some(*dst),
            },
        );
    }

    /// The same cost-ordered tree, covering every preferred route within
    /// `seconds`. Time never replaces cost when choosing a rider's route.
    pub fn forward_time(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32) {
        self.forward_bounded(
            g,
            m,
            src,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: None,
                early: None,
                cap: Cap::NONE,
                pot_target: None,
            },
        );
    }

    /// `forward_time`, stopped also at `factor` times the cost at which half
    /// the directions it has settled are past `seconds`: by then the area
    /// within reach is mostly settled, and a route the rider's model prices
    /// far above its others (a long busy road) would otherwise draw the
    /// search across the whole map. And at `budget` directions settled,
    /// wherever it stands. Every answer cheaper than `frontier()` is final,
    /// as in any tree; `timed_streets` bounds the rest.
    pub fn forward_time_capped(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, factor: f32, budget: usize) {
        self.forward_bounded(
            g,
            m,
            src,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: None,
                early: None,
                cap: Cap::new(factor, budget),
                pot_target: None,
            },
        );
    }

    /// Forward from `src`: for every direction, the rider's cheapest route
    /// to it among those that stay within `seconds` (times `WITHIN_SLACK`)
    /// all the way, and that route's length and time. Unlike `forward_time`,
    /// the search goes on from no direction it reaches that late, so it
    /// covers the area in time and a rim, without first proving, out to
    /// whatever a busy road's price allows, that cheaper routes beyond are
    /// too slow: 65-85% of a capped `forward_time`'s work by bike in Paris
    /// or Los Angeles. Every direction whose cheapest route is in time, or
    /// in the rim, gets that same route; one whose cheapest route is slower
    /// still may get a pricier one in time. For the ways to transit stops
    /// where only what's in time is wanted. And at `budget`
    /// directions settled, wherever it stands.
    pub fn forward_within(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, budget: usize) {
        self.forward_bounded(
            g,
            m,
            src,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: None,
                early: None,
                cap: Cap::within(budget),
                pot_target: None,
            },
        );
    }

    /// Whether the last search ran to its own bound: not paused at a cap or
    /// a budget, nor stopped. Every answer in time is then final.
    pub fn finished(&self) -> bool {
        self.paused.is_none() && self.stopped.is_none()
    }

    /// The least cost the last forward search left queued (infinite if it ran
    /// out): every direction, and every point, cheaper than this is final.
    pub fn frontier(&self) -> f32 {
        self.frontier
    }

    /// Carry a `forward_time_capped` or `backward_time_capped` search that
    /// stopped at its cap on, to `factor` times that cap, or `budget`
    /// directions settled in all. Says whether it had stopped there.
    pub fn widen(&mut self, g: &Graph, m: &Metric, factor: f32, budget: usize) -> bool {
        let Some(mut paused) = self.paused.take() else { return false };
        paused.cap.at *= factor;
        paused.cap.budget = budget;
        if paused.forward {
            self.run_dispatch(g, m, paused, None);
        } else {
            self.run_backward_dispatch(g, m, paused, None);
        }
        true
    }

    /// Stop sooner once every requested point's answer is final: every search
    /// state of both usable directions of its street is settled, or no
    /// unsettled direction could make it any cheaper. Far or disconnected
    /// points still stop at the time bound.
    pub fn forward_time_to(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, targets: &[Snap]) {
        self.forward_time_reach(g, m, src, seconds, targets, &[]);
    }

    /// `forward_time_to` for `near` and `far` points together, where the
    /// caller knows the far ones can't be reached in time (a straight line at
    /// the profile's top speed takes longer). It pauses as soon as every near
    /// point's answer is final, and says whether it did: the near answers are
    /// then the same as the whole search's, and `resume` carries the search on
    /// to where it would have stopped had it not paused, the far points' states
    /// included. The pause never comes later than that stop.
    pub fn forward_time_reach(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, near: &[Snap], far: &[Snap]) -> bool {
        let seed = [Seed::zero(*src)];
        let car_ends = self.take_car_ends(m, &seed, true);
        let near_states = self.target_states(g, m, src, near, &car_ends);
        let mut pending = near_states.clone();
        pending.extend(self.target_states(g, m, src, far, &car_ends));
        let early = (!far.is_empty() || !near.is_empty()).then(|| Early {
            pending: near_states,
            open: near.to_vec(),
            finality: m.nonnegative_turns(),
            countdown: FINAL_CHECK_FIRST,
            interval: FINAL_CHECK_FIRST,
            start: src.edge,
        });
        self.forward_bounded_with_ends(
            g,
            m,
            &seed,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: Some(pending),
                early,
                cap: Cap::NONE,
                pot_target: None,
            },
            car_ends,
        );
        self.paused.is_some()
    }

    /// Carry a paused `forward_time_reach` or `backward_time_reach` on to its
    /// own end, as if it had never paused. Nothing happens if it didn't pause.
    pub fn resume(&mut self, g: &Graph, m: &Metric) {
        let Some(paused) = self.paused.take() else { return };
        if paused.forward {
            self.run_dispatch(g, m, paused, None);
        } else {
            self.run_backward_dispatch(g, m, paused, None);
        }
    }

    fn run_backward_dispatch(&mut self, g: &Graph, m: &Metric, paused: Paused, early: Option<Early>) {
        if m.sided() {
            self.run_backward::<false, true, false, false>(g, m, paused, early, None, None)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.run_backward::<true, false, true, false>(g, m, paused, early, None, None)
            } else {
                self.run_backward::<false, false, true, false>(g, m, paused, early, None, None)
            }
        } else if m.has_via_bans() {
            self.run_backward::<true, false, false, false>(g, m, paused, early, None, None)
        } else {
            self.run_backward::<false, false, false, false>(g, m, paused, early, None, None)
        }
    }

    fn run_dispatch(&mut self, g: &Graph, m: &Metric, paused: Paused, early: Option<Early>) {
        if m.sided() {
            self.run::<false, true, false, false>(g, m, paused, early, None, None)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.run::<true, false, true, false>(g, m, paused, early, None, None)
            } else {
                self.run::<false, false, true, false>(g, m, paused, early, None, None)
            }
        } else if m.has_via_bans() {
            self.run::<true, false, false, false>(g, m, paused, early, None, None)
        } else {
            self.run::<false, false, false, false>(g, m, paused, early, None, None)
        }
    }

    fn run_dispatch_resumable(&mut self, g: &Graph, m: &Metric, paused: Paused, within: WithinRun) {
        if m.sided() {
            self.run::<false, true, false, true>(g, m, paused, None, None, Some(within))
        } else if m.is_car() {
            if m.has_via_bans() {
                self.run::<true, false, true, true>(g, m, paused, None, None, Some(within))
            } else {
                self.run::<false, false, true, true>(g, m, paused, None, None, Some(within))
            }
        } else if m.has_via_bans() {
            self.run::<true, false, false, true>(g, m, paused, None, None, Some(within))
        } else {
            self.run::<false, false, false, true>(g, m, paused, None, None, Some(within))
        }
    }

    fn run_backward_dispatch_resumable(&mut self, g: &Graph, m: &Metric, paused: Paused, within: WithinRun) {
        if m.sided() {
            self.run_backward::<false, true, false, true>(g, m, paused, None, None, Some(within))
        } else if m.is_car() {
            if m.has_via_bans() {
                self.run_backward::<true, false, true, true>(g, m, paused, None, None, Some(within))
            } else {
                self.run_backward::<false, false, true, true>(g, m, paused, None, None, Some(within))
            }
        } else if m.has_via_bans() {
            self.run_backward::<true, false, false, true>(g, m, paused, None, None, Some(within))
        } else {
            self.run_backward::<false, false, false, true>(g, m, paused, None, None, Some(within))
        }
    }

    fn finish_within(&mut self, mut heap: Oct<u32>, fin: WithinFinish) {
        if fin.max_seconds > fin.seconds {
            if fin.in_phase2 {
                self.within_resume = Some(Box::new(WithinResume {
                    forward: fin.forward,
                    seconds: fin.seconds,
                    max_seconds: fin.max_seconds,
                    heap: fin.snap_heap.unwrap(),
                    first_pruned: fin.first_pruned,
                    limit: fin.phase1_limit,
                    settled: fin.phase1_settled,
                    limit_rim: fin.limit_rim,
                    phase2_undo: fin.phase2_undo,
                }));
                heap.clear();
                self.heap = heap;
            } else {
                self.within_resume = Some(Box::new(WithinResume {
                    forward: fin.forward,
                    seconds: fin.seconds,
                    max_seconds: fin.max_seconds,
                    heap,
                    first_pruned: fin.first_pruned,
                    limit: fin.limit,
                    settled: fin.logical_settled,
                    limit_rim: fin.limit_rim,
                    phase2_undo: Vec::new(),
                }));
            }
        } else {
            self.within_resume = None;
            heap.clear();
            self.heap = heap;
        }
    }

    /// Whether every near reach point's answer is final, `next` being the
    /// least cost still queued. Every unsettled direction ends up costing at
    /// least `next`, and with no negative turn costs every way to a point
    /// through one costs that much too; a point already cheaper than `next`
    /// can't change. Its streets needn't be settled: a point partway along a
    /// street Calm avoids is final long before the street's far end is.
    fn near_points_final(&self, g: &Graph, m: &Metric, e: &mut Early, next: f32) -> bool {
        if e.pending.is_empty() {
            return true;
        }
        if !e.finality {
            return false;
        }
        if e.countdown > 0 {
            e.countdown -= 1;
            return false;
        }
        e.open.retain(|s| !self.point_final(g, m, s, e.start, next));
        e.interval = (e.interval * 2).min(FINAL_CHECK_MIN.max(FINAL_CHECK_PER_POINT * e.open.len()));
        e.countdown = e.interval;
        e.open.is_empty()
    }

    /// Whether `to_point(s)` can no longer change, `next` being the least cost
    /// still queued. A way to the point enters its street at one end or the
    /// other: through a search state of one of its directions, `entry` cost
    /// plus the share of the street up to the point. A state's entry is final
    /// once it's below `next` (whatever arrives later costs `next` or more,
    /// plus a turn of nothing or more); one that isn't, or isn't reached yet,
    /// enters at `next` at least, so it can't beat a point already cheaper
    /// than that plus its share. On the start's own street the seeded
    /// directions have no entry: there, only a point cheaper than `next` is.
    /// A point with no entry reached yet isn't final either way (any way to it
    /// so far is through an unsettled arrival), and costs no more to look at.
    fn point_final(&self, g: &Graph, m: &Metric, s: &Snap, start: u32, next: f32) -> bool {
        if LABELS {
            return self.to_point(g, m, s).is_some_and(|v| v.0 < next);
        }
        let car = m.is_car();
        let via = g.via_tables(car);
        // (state, its weight, the share of its direction up to the point).
        let mut entries: Vec<(u32, f32, f64)> = Vec::with_capacity(4);
        for de in [s.edge * 2, s.edge * 2 + 1] {
            if !m.usable(de) || (car && !self.active_car_ends.admits(g, de)) {
                continue;
            }
            let share = if de & 1 == 0 { s.frac } else { 1.0 - s.frac };
            if m.sided() {
                for side in sides::snap_sides(g, s, s.original.unwrap_or(s.point), de) {
                    entries.push((sides::id(g, de, side), m.weight(de) * sides::factor(m, de, side), share));
                }
            } else if m.has_via_bans() {
                entries.extend(via.states::<true>(de).map(|state| (state, m.weight(de), share)));
            } else {
                entries.push((de, m.weight(de), share));
            }
        }
        if entries.is_empty() {
            return true;
        }
        if s.edge != start && entries.iter().all(|&(state, _, _)| !self.get(state).is_finite()) {
            return false;
        }
        let Some((best, _, _)) = self.to_point(g, m, s) else { return false };
        if best < next {
            return true;
        }
        if s.edge == start || !next.is_finite() {
            return false;
        }
        // f32 rounding in `before + w`: only an entry clearly below `next` counts.
        let below = next - next.abs() * 1e-6;
        entries.iter().all(|&(state, w, share)| {
            let reached = self.get(state);
            (reached.is_finite() && reached - w < below) || next + portion(w, share) > best
        })
    }

    /// Mirror of `near_points_final` for backward trees (`backward_time_reach`).
    fn near_points_final_backward(&self, g: &Graph, m: &Metric, e: &mut Early, next: f32) -> bool {
        if e.pending.is_empty() {
            return true;
        }
        if !e.finality {
            return false;
        }
        if e.countdown > 0 {
            e.countdown -= 1;
            return false;
        }
        e.open.retain(|s| !self.point_final_backward(g, m, s, e.start, next));
        e.interval = (e.interval * 2).min(FINAL_CHECK_MIN.max(FINAL_CHECK_PER_POINT * e.open.len()));
        e.countdown = e.interval;
        e.open.is_empty()
    }

    /// Mirror of `point_final` for backward trees: whether `from_point(s)` can
    /// no longer change, `next` being the least cost still queued.
    fn point_final_backward(&self, g: &Graph, m: &Metric, s: &Snap, finish: u32, next: f32) -> bool {
        if LABELS {
            return self.from_point(g, m, s).is_some_and(|v| v.0 < next);
        }
        let car = m.is_car();
        let mut entries: Vec<(u32, f32, f64)> = Vec::with_capacity(4);
        for de in [s.edge * 2, s.edge * 2 + 1] {
            if !m.usable(de) || (car && !self.active_car_ends.admits(g, de)) {
                continue;
            }
            let share = if de & 1 == 0 { 1.0 - s.frac } else { s.frac };
            if m.sided() {
                for side in sides::snap_sides(g, s, s.original.unwrap_or(s.point), de) {
                    entries.push((sides::id(g, de, side), m.weight(de) * sides::factor(m, de, side), share));
                }
            } else {
                // Trips starting on `s.edge` always start in base state `de`.
                entries.push((de, m.weight(de), share));
            }
        }
        if entries.is_empty() {
            return true;
        }
        if s.edge != finish && entries.iter().all(|&(state, _, _)| !self.get(state).is_finite()) {
            return false;
        }
        let Some((best, _, _)) = self.from_point(g, m, s) else { return false };
        if best < next {
            return true;
        }
        if s.edge == finish || !next.is_finite() {
            return false;
        }
        let below = next - next.abs() * 1e-6;
        entries.iter().all(|&(state, w, share)| {
            let reached = self.get(state);
            (reached.is_finite() && reached - w < below) || next + portion(w, share) > best
        })
    }

    /// Every search state that settles a backward reach origin's street, both ways.
    fn target_states_backward(&self, g: &Graph, m: &Metric, dst: &Snap, targets: &[Snap], car_ends: &crate::car::Ends) -> HashSet<u32> {
        let car = m.is_car();
        let states = |de: u32| -> Vec<u32> {
            if m.sided() {
                sides::choices(g, de).iter().map(|&side| sides::id(g, de, side)).collect()
            } else {
                vec![de]
            }
        };
        let mut pending = HashSet::new();
        for t in targets {
            for de in [t.edge * 2, t.edge * 2 + 1] {
                if m.usable(de) && (!car || car_ends.admits(g, de)) {
                    pending.extend(states(de));
                }
            }
            if t.edge == dst.edge {
                for de in [t.edge * 2, t.edge * 2 + 1] {
                    if m.usable(de) && (!car || car_ends.admits(g, de)) {
                        for &out in g.out_arcs(g.head(de)) {
                            if m.usable(out) && (!car || car_ends.admits(g, out)) && (m.sided() || m.turn(de, out).is_finite()) {
                                if m.sided() {
                                    pending.extend(states(out));
                                } else if m.has_via_bans() {
                                    let via = g.via_tables(car);
                                    let next = via.next_state::<true>(de, out);
                                    if next != NONE {
                                        pending.insert(next);
                                    }
                                } else {
                                    pending.insert(out);
                                }
                            }
                        }
                    }
                }
            }
        }
        pending
    }

    /// Every search state that settles a reach point's street, both ways.
    fn target_states(&self, g: &Graph, m: &Metric, src: &Snap, targets: &[Snap], car_ends: &crate::car::Ends) -> HashSet<u32> {
        let car = m.is_car();
        let via = m.has_via_bans().then(|| g.via_tables(car));
        let states = |de: u32| -> Vec<u32> {
            if m.sided() {
                sides::choices(g, de).iter().map(|&side| sides::id(g, de, side)).collect()
            } else if let Some(via) = via {
                via.states::<true>(de).collect()
            } else {
                vec![de]
            }
        };
        let mut pending = HashSet::new();
        for target in targets {
            for de in [target.edge * 2, target.edge * 2 + 1] {
                if !m.usable(de) || (car && !car_ends.admits(g, de)) {
                    continue;
                }
                pending.extend(states(de));
                if target.edge == src.edge {
                    // A point behind the start may need a loop back onto
                    // this street. Its seeded direction alone can't tell us.
                    for &out in g.out_arcs(g.tail(de)) {
                        let arr = out ^ 1;
                        if m.usable(arr) && (!car || car_ends.admits(g, arr)) && (m.sided() || m.turn(arr, de).is_finite()) {
                            pending.extend(states(arr));
                        }
                    }
                }
            }
        }
        pending
    }

    fn forward_bounded(&mut self, g: &Graph, m: &Metric, src: &Snap, spec: ForwardSpec) {
        let seed = [Seed::zero(*src)];
        let car_ends = self.take_car_ends(m, &seed, true);
        self.forward_bounded_with_ends(g, m, &seed, spec, car_ends);
    }

    fn forward_bounded_with_ends(&mut self, g: &Graph, m: &Metric, seeds: &[Seed], spec: ForwardSpec, car_ends: crate::car::Ends) {
        if m.sided() {
            self.forward_with::<false, true, false, false>(g, m, seeds, spec, car_ends, 0.0)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.forward_with::<true, false, true, false>(g, m, seeds, spec, car_ends, 0.0)
            } else {
                self.forward_with::<false, false, true, false>(g, m, seeds, spec, car_ends, 0.0)
            }
        } else if m.has_via_bans() {
            self.forward_with::<true, false, false, false>(g, m, seeds, spec, car_ends, 0.0)
        } else {
            self.forward_with::<false, false, false, false>(g, m, seeds, spec, car_ends, 0.0)
        }
    }

    fn forward_bounded_with_ends_resumable(&mut self, g: &Graph, m: &Metric, seeds: &[Seed], spec: ForwardSpec, car_ends: crate::car::Ends, max_seconds: f32) {
        if m.sided() {
            self.forward_with::<false, true, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.forward_with::<true, false, true, true>(g, m, seeds, spec, car_ends, max_seconds)
            } else {
                self.forward_with::<false, false, true, true>(g, m, seeds, spec, car_ends, max_seconds)
            }
        } else if m.has_via_bans() {
            self.forward_with::<true, false, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        } else {
            self.forward_with::<false, false, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        }
    }

    fn forward_with<const VIA: bool, const SIDES: bool, const CAR: bool, const RESUMABLE: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        seeds: &[Seed],
        spec: ForwardSpec,
        car_ends: crate::car::Ends,
        max_seconds: f32,
    ) {
        let ForwardSpec {
            bound,
            pending,
            early,
            cap,
            pot_target,
        } = spec;
        let mut limit = match bound {
            ForwardBound::Trip { cost, .. } => cost,
            ForwardBound::Time(_) => 0.0,
        };
        let via = g.via_tables(CAR);
        let want_parents = std::mem::take(&mut self.want_parents);
        self.trim();
        self.backward = false;
        self.active_car_ends = car_ends;
        if SIDES {
            self.state.ensure(sides::offset(g) as usize + g.n_edges() * 2);
            self.rings.reset();
        }
        if VIA {
            self.state.ensure(via.len());
        }
        self.state.reset();
        if want_parents {
            self.parents = Some(ParentMap::with_capacity_and_hasher(1024, Default::default()));
        }
        if seeds.len() == 1
            && let Some(dir) = seeds[0].snap.dir
        {
            let s = &seeds[0].snap;
            let share = if dir == 0 { 1.0 - s.frac } else { s.frac };
            if share <= 1e-9 {
                let el = g.edge_len(s.edge as usize);
                self.zero_seed = Some((s.edge * 2 + u32::from(dir), portion(el, share)));
            }
        }
        self.prepare_seeds(g, seeds);
        self.settled = 0;
        self.frontier = INF;
        self.stopped = self.control.stop(0);
        if self.stopped.is_some() {
            return;
        }
        if pending.as_ref().is_some_and(HashSet::is_empty) {
            return;
        }
        let mut tree_pot = if let Some(dst) = pot_target
            && m.bounded_by_potential()
            && (m.potential.is_some() || m.dist_potential.is_some())
        {
            let mut tp = self.tree_pot.take().unwrap_or_default();
            if tp.prepare(g, m, &dst, limit, false) {
                Some(tp)
            } else {
                self.tree_pot = Some(tp);
                None
            }
        } else {
            None
        };
        self.pairs.begin();
        let mut heap = std::mem::take(&mut self.heap);
        heap.clear();
        let mut limit_rim = Vec::new();
        for (seed_index, seed) in seeds.iter().enumerate() {
            let src = &seed.snap;
            let el = g.edge_len(src.edge as usize);
            for (de, share) in [(src.edge * 2, 1.0 - src.frac), (src.edge * 2 + 1, src.frac)] {
                if m.usable(de) && src.allows(de) && (!CAR || self.active_car_ends.admits(g, de)) {
                    let choices = if SIDES {
                        sides::snap_sides(g, src, src.original.unwrap_or(src.point), de)
                    } else {
                        vec![sides::UNSIDED]
                    };
                    for side in choices {
                        let id = if SIDES { sides::id(g, de, side) } else { de };
                        let w = m.weight(de) * if SIDES { sides::factor(m, de, side) } else { 1.0 };
                        let part = portion(w, share);
                        let time = portion(m.seconds(de), share);
                        let d = if LABELS { seed.cost + part } else { part };
                        let t = if LABELS { seed.seconds + time } else { time };
                        if let ForwardBound::Time(seconds) = bound {
                            if LABELS {
                                limit = limit.max(seed.cost + part * time_share(time, (seconds - seed.seconds).max(0.0)));
                            } else {
                                let ts = time_share(t, seconds);
                                limit = limit.max(d * ts);
                                if RESUMABLE && max_seconds > seconds && ts < 1.0 {
                                    limit_rim.push(LimitArc {
                                        before: 0.0,
                                        w: d,
                                        t_enter: 0.0,
                                        secs: t,
                                    });
                                }
                            }
                        }
                        if LABELS && d >= self.get(id) {
                            continue;
                        }
                        self.set_seed(id, seed_index);
                        self.state.set(id, (d, portion(el, share), t));
                        if let Some(parents) = &mut self.parents {
                            parents.insert(id, NONE);
                        }
                        let within = match bound {
                            ForwardBound::Trip { goal, cost } => trip_within(g, m, &mut tree_pot.as_deref_mut(), g.head(de), goal, d, cost),
                            ForwardBound::Time(_) => true,
                        };
                        if within {
                            heap.push(d, id);
                        }
                    }
                }
            }
        }
        let within = RESUMABLE.then_some(WithinRun {
            max_seconds,
            logical_settled: 0,
            first_pruned: None,
            limit_rim,
        });
        self.run::<VIA, SIDES, CAR, RESUMABLE>(
            g,
            m,
            Paused {
                heap,
                limit,
                bound,
                pending,
                cap,
                forward: true,
            },
            early,
            tree_pot.as_deref_mut(),
            within,
        );
        if tree_pot.is_some() {
            self.tree_pot = tree_pot;
        }
    }

    /// The loop of `forward_with`, from wherever it stands.
    fn run<const VIA: bool, const SIDES: bool, const CAR: bool, const RESUMABLE: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        at: Paused,
        mut early: Option<Early>,
        mut pot: Option<&mut TreePotentials>,
        within: Option<WithinRun>,
    ) {
        let Paused {
            mut heap,
            mut limit,
            bound,
            mut pending,
            mut cap,
            ..
        } = at;
        let (within_max, mut logical_settled, mut first_pruned, mut limit_rim) = if RESUMABLE {
            let w = within.unwrap();
            (w.max_seconds, w.logical_settled, w.first_pruned, w.limit_rim)
        } else {
            (0.0, 0, None, Vec::new())
        };
        let within_seconds = match bound {
            ForwardBound::Time(s) => s,
            ForwardBound::Trip { .. } => 0.0,
        };
        let record_resume = RESUMABLE && within_max > within_seconds;
        let mut in_phase2 = false;
        let mut snap_heap: Option<Oct<u32>> = None;
        let mut snap_first_pruned: Option<(f32, u32)> = None;
        let mut phase1_limit = limit;
        let mut phase1_settled = logical_settled;
        let mut phase2_undo: Vec<(u32, f32, f32, f32)> = Vec::new();

        let mut bounded_at = None;
        let control = self.control.clone();
        let mut work = control.batch();
        let via = g.via_tables(CAR);
        let mut reader = m.fast_reader();
        let paged = reader.is_paged();
        let no_u_turn = !CAR && !m.p.u_turn.is_finite();
        let nonnegative_turns = m.nonnegative_turns();
        let max_turn = m.max_finite_turn();
        let car_prefers_turns = CAR && (m.p.car_turn_extra != 0.0 || m.p.car_bend_extra != 0.0);
        loop {
            // Before each settle: pause once every near reach point is final.
            // Nothing below changes for it, so the search goes on (`resume`)
            // exactly as if it hadn't paused.
            // Or at the cost cap or the budget, short of the bound: `widen`
            // goes on from there.
            let next = if RESUMABLE {
                first_pruned.map_or_else(|| heap.peek_key().unwrap_or(INF), |(k, _)| k)
            } else {
                heap.peek_key().unwrap_or(INF)
            };
            let cur_settled = if RESUMABLE { logical_settled } else { self.settled };
            let capped = (next > cap.at || cur_settled >= cap.budget) && next <= limit;
            if capped || early.as_mut().is_some_and(|e| self.near_points_final(g, m, e, next)) {
                if capped || LABELS {
                    self.frontier = next;
                }
                if RESUMABLE {
                    drop(work);
                    self.finish_within(
                        heap,
                        WithinFinish {
                            forward: true,
                            seconds: within_seconds,
                            max_seconds: within_max,
                            limit,
                            logical_settled,
                            in_phase2,
                            snap_heap,
                            first_pruned: if in_phase2 { snap_first_pruned } else { first_pruned },
                            phase1_limit,
                            phase1_settled,
                            limit_rim,
                            phase2_undo,
                        },
                    );
                    return;
                }
                self.paused = Some(Paused {
                    heap,
                    limit,
                    bound,
                    pending,
                    cap,
                    forward: true,
                });
                return;
            }
            if RESUMABLE {
                if next == INF {
                    break;
                }
                if self.control.is_cancelled() {
                    self.stopped = Some(SearchStopped::Cancelled);
                    heap.clear();
                    self.heap = heap;
                    return;
                }
                if next > limit {
                    bounded_at = Some(next);
                    break;
                }
            }
            let Some((key, de)) = (if RESUMABLE { first_pruned.take().or_else(|| heap.pop()) } else { heap.pop() }) else {
                break;
            };
            if !RESUMABLE {
                if self.control.is_cancelled() {
                    self.stopped = Some(SearchStopped::Cancelled);
                    heap.clear();
                    self.heap = heap;
                    return;
                }
                if key > limit {
                    bounded_at = Some(key);
                    break;
                }
            }
            let d = self.state.cost(de);
            if key > d {
                continue;
            }
            let (l, t) = self.state.meta_of(de);
            self.stopped = work.settle(if RESUMABLE { logical_settled } else { self.settled });
            if self.stopped.is_some() {
                if LABELS {
                    self.frontier = key;
                }
                heap.clear();
                self.heap = heap;
                return;
            }
            if RESUMABLE && record_resume && !in_phase2 && t > within_seconds * cap.prune {
                snap_heap = Some(clone_oct(&mut heap));
                snap_first_pruned = Some((key, de));
                phase1_limit = limit;
                phase1_settled = logical_settled;
                in_phase2 = true;
            }
            self.settled += 1;
            if RESUMABLE {
                logical_settled += 1;
            }
            // Labelled trees keep near targets only in Early: emptying them
            // must pause before the next settle, after expanding this state.
            if LABELS && let Some(e) = &mut early {
                e.pending.remove(&de);
            }
            // Ordinary trees' near states are among their targets.
            if let Some(targets) = &mut pending
                && targets.remove(&de)
            {
                if !LABELS && let Some(e) = &mut early {
                    e.pending.remove(&de);
                }
                if targets.is_empty() {
                    break;
                }
            }
            if let ForwardBound::Time(seconds) = bound
                && cap.at == INF
                && cap.factor < INF
            {
                if t > seconds {
                    cap.past += 1;
                } else {
                    cap.within += 1;
                }
                if cap.past >= cap.within {
                    cap.at = cap.factor * key;
                }
            }
            if let ForwardBound::Time(seconds) = bound
                && t > seconds * cap.prune
            {
                continue;
            }
            let record_rim = RESUMABLE && record_resume && !in_phase2;
            if SIDES {
                let (physical, side) = sides::decode(g, de);
                let v = g.head(physical);
                let arcs = g.out_arcs(v);
                let ring = if arcs.iter().any(|&a| sides::sided(g, a)) {
                    Some(self.rings.at(g, m, v))
                } else {
                    None
                };
                let i = if ring.is_some() {
                    arcs.iter().position(|&a| a == physical ^ 1).unwrap()
                } else {
                    0
                };
                if ring.is_none() {
                    m.turns_from(physical, &mut self.turns);
                }
                let zero_seed_uturn = self.zero_seed.is_some_and(|(zde, zl)| {
                    physical == zde
                        && match &self.parents {
                            Some(p) => p.get(&de).copied().unwrap_or(NONE) == NONE,
                            None => l == zl,
                        }
                });
                for (j, &arc) in arcs.iter().enumerate() {
                    if zero_seed_uturn && arc == physical ^ 1 {
                        continue;
                    }
                    let (base_w, secs) = if paged { reader.weight_and_seconds(arc) } else { self.pairs.get(m, arc) };
                    if !base_w.is_finite() {
                        continue;
                    }
                    let el = g.edge_len((arc >> 1) as usize);
                    for &os in sides::choices(g, arc) {
                        let turn = ring.map_or_else(|| self.turns[j], |r| r.turn(g, m, sides::ArmMove::new(physical, side, arc, os), i, j));
                        if !turn.is_finite() {
                            continue;
                        }
                        let w = base_w * sides::factor(m, arc, os);
                        if !w.is_finite() {
                            continue;
                        }
                        let before = d + turn;
                        let nd = before + w;
                        if let ForwardBound::Time(seconds) = bound
                            && nd.is_finite()
                        {
                            if t <= seconds {
                                let ts = time_share(secs, seconds - t);
                                limit = limit.max(before + w * ts);
                                if record_rim && ts < 1.0 && nd > limit {
                                    limit_rim.push(LimitArc { before, w, t_enter: t, secs });
                                }
                            } else if record_rim && t <= within_max && nd > limit {
                                limit_rim.push(LimitArc { before, w, t_enter: t, secs });
                            }
                        }
                        let next = sides::id(g, arc, os);
                        if nd < self.state.cost(next) {
                            let within = match bound {
                                ForwardBound::Trip { goal, .. } => trip_within(g, m, &mut pot, g.head(arc), goal, nd, limit),
                                ForwardBound::Time(_) => true,
                            };
                            if within {
                                Self::copy_label(&mut self.seeds, de, next);
                                set_tree_state::<RESUMABLE>(&mut self.state, in_phase2, &mut phase2_undo, next, (nd, l + el, t + secs));
                                if let Some(parents) = &mut self.parents {
                                    parents.insert(next, de);
                                }
                                heap.push(nd, next);
                            }
                        }
                    }
                }
            } else {
                let physical = via.physical::<VIA>(de);
                let v = g.head(physical);
                let arcs = g.out_arcs(v);
                let via_turns = if VIA { via.turns_at(de, v) } else { &[] };
                let time_bound = match bound {
                    ForwardBound::Time(_) if record_rim && t <= within_max => Some(within_max),
                    ForwardBound::Time(seconds) if t <= seconds => Some(seconds),
                    _ => None,
                };
                let car_ends = &self.active_car_ends;
                let zero_seed_uturn = self.zero_seed.is_some_and(|(zde, zl)| {
                    physical == zde
                        && match &self.parents {
                            Some(p) => p.get(&de).copied().unwrap_or(NONE) == NONE,
                            None => l == zl,
                        }
                });
                let mut seen = [(0.0f32, 0.0f32, f32::NAN); 16];
                m.turns_from_allowed(physical, &mut self.turns, |i, arc| {
                    if (no_u_turn || zero_seed_uturn) && arc == physical ^ 1 {
                        return false;
                    }
                    if CAR && !car_ends.admits(g, arc) {
                        return false;
                    }
                    let (w, secs) = if paged { reader.weight_and_seconds(arc) } else { self.pairs.get(m, arc) };
                    if !w.is_finite() {
                        return false;
                    }
                    let label = if nonnegative_turns && via_turns.is_empty() {
                        let label = self.state.cost(arc);
                        if d + w >= label {
                            let can_raise_limit = match time_bound {
                                Some(seconds) => d + max_turn + w * time_share(secs, seconds - t) > limit,
                                None => false,
                            };
                            if !can_raise_limit {
                                return false;
                            }
                        }
                        label
                    } else {
                        f32::NAN
                    };
                    if let Some(s) = seen.get_mut(i) {
                        *s = (w, secs, label);
                    }
                    true
                });
                if via_turns.is_empty() {
                    for (j, (&arc, &turn)) in arcs.iter().zip(&self.turns).enumerate() {
                        if !turn.is_finite() {
                            continue;
                        }
                        let (w, secs, label) = if let Some(&s) = seen.get(j) {
                            s
                        } else {
                            let (w, secs) = if paged { reader.weight_and_seconds(arc) } else { self.pairs.get(m, arc) };
                            (w, secs, f32::NAN)
                        };
                        if !w.is_finite() {
                            continue;
                        }
                        let before = d + turn;
                        let nd = before + w;
                        let mut car_t_enter = None;
                        if let ForwardBound::Time(seconds) = bound
                            && nd.is_finite()
                        {
                            if t <= seconds {
                                let t_enter = if CAR {
                                    let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                    let te = t + turn_secs;
                                    car_t_enter = Some(te);
                                    te
                                } else {
                                    t
                                };
                                if t_enter <= seconds {
                                    let ts = time_share(secs, seconds - t_enter);
                                    limit = limit.max(before + w * ts);
                                    if record_rim && ts < 1.0 && nd > limit {
                                        limit_rim.push(LimitArc { before, w, t_enter, secs });
                                    }
                                } else if record_rim && t_enter <= within_max && nd > limit {
                                    limit_rim.push(LimitArc { before, w, t_enter, secs });
                                }
                            } else if record_rim && t <= within_max && nd > limit {
                                let t_enter = if CAR {
                                    let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                    let te = t + turn_secs;
                                    car_t_enter = Some(te);
                                    te
                                } else {
                                    t
                                };
                                if t_enter <= within_max {
                                    limit_rim.push(LimitArc { before, w, t_enter, secs });
                                }
                            }
                        }
                        let label = if label.is_nan() { self.state.cost(arc) } else { label };
                        if nd < label {
                            let within = match bound {
                                ForwardBound::Trip { goal, .. } => trip_within(g, m, &mut pot, g.head(arc), goal, nd, limit),
                                ForwardBound::Time(_) => true,
                            };
                            if within {
                                Self::copy_label(&mut self.seeds, de, arc);
                                let nt = if CAR {
                                    let t_enter = car_t_enter.unwrap_or_else(|| {
                                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                        t + turn_secs
                                    });
                                    t_enter + secs
                                } else {
                                    t + secs
                                };
                                set_tree_state::<RESUMABLE>(&mut self.state, in_phase2, &mut phase2_undo, arc, (nd, l + g.edge_len((arc >> 1) as usize), nt));
                                if let Some(parents) = &mut self.parents {
                                    parents.insert(arc, de);
                                }
                                heap.push(nd, arc);
                            }
                        }
                    }
                } else {
                    for (j, (&arc, &turn)) in arcs.iter().zip(&self.turns).enumerate() {
                        if !turn.is_finite() {
                            continue;
                        }
                        let next = via_turns.binary_search_by_key(&arc, |r| r[1]).map_or(arc, |idx| via_turns[idx][2]);
                        if next == NONE {
                            continue;
                        }
                        let (w, secs) = if let Some(&(w, secs, _)) = seen.get(j) {
                            (w, secs)
                        } else if paged {
                            reader.weight_and_seconds(arc)
                        } else {
                            self.pairs.get(m, arc)
                        };
                        if !w.is_finite() {
                            continue;
                        }
                        let before = d + turn;
                        let nd = before + w;
                        let mut car_t_enter = None;
                        if let ForwardBound::Time(seconds) = bound
                            && nd.is_finite()
                        {
                            if t <= seconds {
                                let t_enter = if CAR {
                                    let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                    let te = t + turn_secs;
                                    car_t_enter = Some(te);
                                    te
                                } else {
                                    t
                                };
                                if t_enter <= seconds {
                                    let ts = time_share(secs, seconds - t_enter);
                                    limit = limit.max(before + w * ts);
                                    if record_rim && ts < 1.0 && nd > limit {
                                        limit_rim.push(LimitArc { before, w, t_enter, secs });
                                    }
                                } else if record_rim && t_enter <= within_max && nd > limit {
                                    limit_rim.push(LimitArc { before, w, t_enter, secs });
                                }
                            } else if record_rim && t <= within_max && nd > limit {
                                let t_enter = if CAR {
                                    let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                    let te = t + turn_secs;
                                    car_t_enter = Some(te);
                                    te
                                } else {
                                    t
                                };
                                if t_enter <= within_max {
                                    limit_rim.push(LimitArc { before, w, t_enter, secs });
                                }
                            }
                        }
                        if nd < self.state.cost(next) {
                            let within = match bound {
                                ForwardBound::Trip { goal, .. } => trip_within(g, m, &mut pot, g.head(arc), goal, nd, limit),
                                ForwardBound::Time(_) => true,
                            };
                            if within {
                                Self::copy_label(&mut self.seeds, de, next);
                                let nt = if CAR {
                                    let t_enter = car_t_enter.unwrap_or_else(|| {
                                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(physical, arc) } else { turn };
                                        t + turn_secs
                                    });
                                    t_enter + secs
                                } else {
                                    t + secs
                                };
                                set_tree_state::<RESUMABLE>(
                                    &mut self.state,
                                    in_phase2,
                                    &mut phase2_undo,
                                    next,
                                    (nd, l + g.edge_len((arc >> 1) as usize), nt),
                                );
                                if let Some(parents) = &mut self.parents {
                                    parents.insert(next, de);
                                }
                                heap.push(nd, next);
                            }
                        }
                    }
                }
            }
        }
        drop(work);
        self.frontier = bounded_at.unwrap_or_else(|| {
            if RESUMABLE {
                first_pruned.map_or_else(|| heap.peek_key().unwrap_or(INF), |(k, _)| k)
            } else {
                heap.peek_key().unwrap_or(INF)
            }
        });
        if RESUMABLE {
            self.finish_within(
                heap,
                WithinFinish {
                    forward: true,
                    seconds: within_seconds,
                    max_seconds: within_max,
                    limit,
                    logical_settled,
                    in_phase2,
                    snap_heap,
                    first_pruned: if in_phase2 { snap_first_pruned } else { first_pruned },
                    phase1_limit,
                    phase1_settled,
                    limit_rim,
                    phase2_undo,
                },
            );
        } else {
            heap.clear();
            self.heap = heap;
        }
    }

    /// Backward into `dst`: the cost from the start of each direction,
    /// travelling it, to `dst`, within `limit` of a trip from `origin`.
    pub fn backward(&mut self, g: &Graph, m: &Metric, dst: &Snap, origin: [f64; 2], limit: f32) {
        self.backward_bounded(g, m, dst, ForwardBound::Trip { goal: origin, cost: limit }, Cap::NONE, None);
    }

    /// `backward`, pruned by `m`'s admissible reverse hierarchy potentials from
    /// `src` whenever available (falling back to the straight-line bound otherwise).
    /// Every state that can lie on a `src -> stop -> dst` trip of cost `<= limit`
    /// is explored identically to `backward`.
    pub fn backward_from(&mut self, g: &Graph, m: &Metric, dst: &Snap, src: &Snap, limit: f32) {
        self.backward_bounded(g, m, dst, ForwardBound::Trip { goal: src.point, cost: limit }, Cap::NONE, Some(*src));
    }

    /// Backward into `dst`, covering every preferred route into it that
    /// takes `seconds` or less: `forward_time`'s mirror, for the ways from
    /// many places (transit stops) to one finish. Time never replaces cost
    /// when choosing the route. As `forward_time_capped`, it stops too at
    /// `factor` times the cost at which half the directions it has settled
    /// are past `seconds` (INF for no such stop).
    pub fn backward_time(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, factor: f32) {
        self.backward_bounded(g, m, dst, ForwardBound::Time(seconds), Cap::new(factor, usize::MAX), None);
    }

    /// `forward_within`'s mirror: into `dst`, the rider's cheapest route
    /// from every direction among those that keep within `seconds` all the
    /// way, going on from no direction too far out in time.
    pub fn backward_within(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, budget: usize) {
        self.backward_bounded(g, m, dst, ForwardBound::Time(seconds), Cap::within(budget), None);
    }

    /// `forward_time_capped`'s mirror: backward into `dst`, stopped also at
    /// `factor` times the cost at which half the settled directions are past
    /// `seconds`, and at `budget` settled directions. `widen` continues it.
    pub fn backward_time_capped(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, factor: f32, budget: usize) {
        self.backward_bounded_spec(
            g,
            m,
            dst,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: None,
                early: None,
                cap: Cap::new(factor, budget),
                pot_target: None,
            },
        );
    }

    /// `forward_time_to`'s mirror: backward into `dst`, stopping sooner once
    /// every origin in `targets` is final.
    pub fn backward_time_to(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, targets: &[Snap]) {
        self.backward_time_reach(g, m, dst, seconds, targets, &[]);
    }

    /// `forward_time_reach`'s mirror: backward into `dst` for `near` and `far`
    /// origins together, pausing as soon as every `near` origin's answer is
    /// final. `resume` carries the search on to its own end.
    pub fn backward_time_reach(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, near: &[Snap], far: &[Snap]) -> bool {
        let seed = [Seed::zero(*dst)];
        let car_ends = self.take_car_ends(m, &seed, false);
        let near_states = self.target_states_backward(g, m, dst, near, &car_ends);
        let mut pending = near_states.clone();
        pending.extend(self.target_states_backward(g, m, dst, far, &car_ends));
        let early = (!far.is_empty() || !near.is_empty()).then(|| Early {
            pending: near_states,
            open: near.to_vec(),
            finality: m.nonnegative_turns(),
            countdown: FINAL_CHECK_FIRST,
            interval: FINAL_CHECK_FIRST,
            start: dst.edge,
        });
        self.backward_bounded_spec_with_ends(
            g,
            m,
            &seed,
            ForwardSpec {
                bound: ForwardBound::Time(seconds),
                pending: Some(pending),
                early,
                cap: Cap::NONE,
                pot_target: None,
            },
            car_ends,
        );
        self.paused.is_some()
    }

    fn backward_bounded(&mut self, g: &Graph, m: &Metric, dst: &Snap, bound: ForwardBound, cap: Cap, pot_target: Option<Snap>) {
        self.backward_bounded_spec(
            g,
            m,
            dst,
            ForwardSpec {
                bound,
                pending: None,
                early: None,
                cap,
                pot_target,
            },
        );
    }

    fn backward_bounded_spec(&mut self, g: &Graph, m: &Metric, dst: &Snap, spec: ForwardSpec) {
        let seed = [Seed::zero(*dst)];
        let car_ends = self.take_car_ends(m, &seed, false);
        self.backward_bounded_spec_with_ends(g, m, &seed, spec, car_ends);
    }

    #[allow(clippy::too_many_arguments)]
    fn backward_bounded_with_ends(
        &mut self,
        g: &Graph,
        m: &Metric,
        seeds: &[Seed],
        bound: ForwardBound,
        cap: Cap,
        car_ends: crate::car::Ends,
        pot_target: Option<Snap>,
    ) {
        self.backward_bounded_spec_with_ends(
            g,
            m,
            seeds,
            ForwardSpec {
                bound,
                pending: None,
                early: None,
                cap,
                pot_target,
            },
            car_ends,
        );
    }

    fn backward_bounded_spec_with_ends(&mut self, g: &Graph, m: &Metric, seeds: &[Seed], spec: ForwardSpec, car_ends: crate::car::Ends) {
        if m.sided() {
            self.backward_with::<false, true, false, false>(g, m, seeds, spec, car_ends, 0.0)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.backward_with::<true, false, true, false>(g, m, seeds, spec, car_ends, 0.0)
            } else {
                self.backward_with::<false, false, true, false>(g, m, seeds, spec, car_ends, 0.0)
            }
        } else if m.has_via_bans() {
            self.backward_with::<true, false, false, false>(g, m, seeds, spec, car_ends, 0.0)
        } else {
            self.backward_with::<false, false, false, false>(g, m, seeds, spec, car_ends, 0.0)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn backward_bounded_with_ends_resumable(
        &mut self,
        g: &Graph,
        m: &Metric,
        seeds: &[Seed],
        bound: ForwardBound,
        cap: Cap,
        car_ends: crate::car::Ends,
        max_seconds: f32,
    ) {
        let spec = ForwardSpec {
            bound,
            pending: None,
            early: None,
            cap,
            pot_target: None,
        };
        if m.sided() {
            self.backward_with::<false, true, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.backward_with::<true, false, true, true>(g, m, seeds, spec, car_ends, max_seconds)
            } else {
                self.backward_with::<false, false, true, true>(g, m, seeds, spec, car_ends, max_seconds)
            }
        } else if m.has_via_bans() {
            self.backward_with::<true, false, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        } else {
            self.backward_with::<false, false, false, true>(g, m, seeds, spec, car_ends, max_seconds)
        }
    }

    fn backward_with<const VIA: bool, const SIDES: bool, const CAR: bool, const RESUMABLE: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        seeds: &[Seed],
        spec: ForwardSpec,
        car_ends: crate::car::Ends,
        max_seconds: f32,
    ) {
        let ForwardSpec {
            bound,
            pending,
            early,
            cap,
            pot_target,
        } = spec;
        let mut limit = match bound {
            ForwardBound::Trip { cost, .. } => cost,
            ForwardBound::Time(_) => 0.0,
        };
        let via = g.via_tables(CAR);
        let want_parents = std::mem::take(&mut self.want_parents);
        self.trim();
        self.backward = true;
        self.active_car_ends = car_ends;
        if SIDES {
            self.state.ensure(sides::offset(g) as usize + g.n_edges() * 2);
            self.rings.reset();
        }
        if VIA {
            self.state.ensure(via.len());
        }
        self.state.reset();
        if want_parents {
            self.parents = Some(ParentMap::with_capacity_and_hasher(1024, Default::default()));
        }
        if seeds.len() == 1
            && let Some(dir) = seeds[0].snap.dir
        {
            let s = &seeds[0].snap;
            let share = if dir == 0 { s.frac } else { 1.0 - s.frac };
            if share <= 1e-9 {
                let el = g.edge_len(s.edge as usize);
                self.zero_seed = Some((s.edge * 2 + u32::from(dir), portion(el, share)));
            }
        }
        self.prepare_seeds(g, seeds);
        self.settled = 0;
        self.frontier = INF;
        self.stopped = self.control.stop(0);
        if self.stopped.is_some() {
            return;
        }
        if pending.as_ref().is_some_and(HashSet::is_empty) {
            return;
        }
        let mut tree_pot = if let Some(src) = pot_target
            && m.bounded_by_potential()
            && (m.potential.is_some() || m.dist_potential.is_some())
        {
            let mut tp = self.tree_pot.take().unwrap_or_default();
            if tp.prepare(g, m, &src, limit, true) {
                Some(tp)
            } else {
                self.tree_pot = Some(tp);
                None
            }
        } else {
            None
        };
        self.pairs.begin();
        let mut heap = std::mem::take(&mut self.heap);
        heap.clear();
        let mut limit_rim = Vec::new();
        for (seed_index, seed) in seeds.iter().enumerate() {
            let dst = &seed.snap;
            let el = g.edge_len(dst.edge as usize);
            for (de, share) in [(dst.edge * 2, dst.frac), (dst.edge * 2 + 1, 1.0 - dst.frac)] {
                if m.usable(de) && dst.allows(de) && (!CAR || self.active_car_ends.admits(g, de)) {
                    let choices = if SIDES {
                        sides::snap_sides(g, dst, dst.original.unwrap_or(dst.point), de)
                    } else {
                        vec![sides::UNSIDED]
                    };
                    for side in choices {
                        let part = portion(m.weight(de) * if SIDES { sides::factor(m, de, side) } else { 1.0 }, share);
                        let time = portion(m.seconds(de), share);
                        let d = if LABELS { seed.cost + part } else { part };
                        let t = if LABELS { seed.seconds + time } else { time };
                        if let ForwardBound::Time(seconds) = bound {
                            if LABELS {
                                limit = limit.max(seed.cost + part * time_share(time, (seconds - seed.seconds).max(0.0)));
                            } else {
                                let ts = time_share(t, seconds);
                                limit = limit.max(d * ts);
                                if RESUMABLE && max_seconds > seconds && ts < 1.0 {
                                    limit_rim.push(LimitArc {
                                        before: 0.0,
                                        w: d,
                                        t_enter: 0.0,
                                        secs: t,
                                    });
                                }
                            }
                        }
                        for state in via.states::<VIA>(de) {
                            let state = if SIDES { sides::id(g, de, side) } else { state };
                            if LABELS && d >= self.get(state) {
                                continue;
                            }
                            self.set_seed(state, seed_index);
                            self.state.set(state, (d, portion(el, share), t));
                            if let Some(parents) = &mut self.parents {
                                parents.insert(state, NONE);
                            }
                            let within = match bound {
                                ForwardBound::Trip { goal, cost } => trip_within(g, m, &mut tree_pot.as_deref_mut(), g.tail(de), goal, d, cost),
                                ForwardBound::Time(_) => true,
                            };
                            if within {
                                heap.push(d, state);
                            }
                        }
                    }
                }
            }
        }
        let within = RESUMABLE.then_some(WithinRun {
            max_seconds,
            logical_settled: 0,
            first_pruned: None,
            limit_rim,
        });
        self.run_backward::<VIA, SIDES, CAR, RESUMABLE>(
            g,
            m,
            Paused {
                heap,
                limit,
                bound,
                pending,
                cap,
                forward: false,
            },
            early,
            tree_pot.as_deref_mut(),
            within,
        );
        if tree_pot.is_some() {
            self.tree_pot = tree_pot;
        }
    }

    fn run_backward<const VIA: bool, const SIDES: bool, const CAR: bool, const RESUMABLE: bool>(
        &mut self,
        g: &Graph,
        m: &Metric,
        at: Paused,
        mut early: Option<Early>,
        mut pot: Option<&mut TreePotentials>,
        within: Option<WithinRun>,
    ) {
        let Paused {
            mut heap,
            mut limit,
            bound,
            mut pending,
            mut cap,
            ..
        } = at;
        let origin = match bound {
            ForwardBound::Trip { goal, .. } => goal,
            ForwardBound::Time(_) => [0.0, 0.0],
        };
        let (within_max, mut logical_settled, mut first_pruned, mut limit_rim) = if RESUMABLE {
            let w = within.unwrap();
            (w.max_seconds, w.logical_settled, w.first_pruned, w.limit_rim)
        } else {
            (0.0, 0, None, Vec::new())
        };
        let within_seconds = match bound {
            ForwardBound::Time(s) => s,
            ForwardBound::Trip { .. } => 0.0,
        };
        let record_resume = RESUMABLE && within_max > within_seconds;
        let mut in_phase2 = false;
        let mut snap_heap: Option<Oct<u32>> = None;
        let mut snap_first_pruned: Option<(f32, u32)> = None;
        let mut phase1_limit = limit;
        let mut phase1_settled = logical_settled;
        let mut phase2_undo: Vec<(u32, f32, f32, f32)> = Vec::new();
        let mut bounded_at = None;

        let via = g.via_tables(CAR);
        let control = self.control.clone();
        let mut work = control.batch();
        let mut reader = m.fast_reader();
        let paged = reader.is_paged();
        let nonnegative_turns = m.nonnegative_turns();
        let car_prefers_turns = CAR && (m.p.car_turn_extra != 0.0 || m.p.car_bend_extra != 0.0);
        loop {
            let next = if RESUMABLE {
                first_pruned.map_or_else(|| heap.peek_key().unwrap_or(INF), |(k, _)| k)
            } else {
                heap.peek_key().unwrap_or(INF)
            };
            let cur_settled = if RESUMABLE { logical_settled } else { self.settled };
            let capped = (next > cap.at || cur_settled >= cap.budget) && next <= limit;
            if capped || early.as_mut().is_some_and(|e| self.near_points_final_backward(g, m, e, next)) {
                if capped || LABELS {
                    self.frontier = next;
                }
                if RESUMABLE {
                    drop(work);
                    self.finish_within(
                        heap,
                        WithinFinish {
                            forward: false,
                            seconds: within_seconds,
                            max_seconds: within_max,
                            limit,
                            logical_settled,
                            in_phase2,
                            snap_heap,
                            first_pruned: if in_phase2 { snap_first_pruned } else { first_pruned },
                            phase1_limit,
                            phase1_settled,
                            limit_rim,
                            phase2_undo,
                        },
                    );
                    return;
                }
                self.paused = Some(Paused {
                    heap,
                    limit,
                    bound,
                    pending,
                    cap,
                    forward: false,
                });
                return;
            }
            if RESUMABLE {
                if next == INF {
                    break;
                }
                if self.control.is_cancelled() {
                    self.stopped = Some(SearchStopped::Cancelled);
                    heap.clear();
                    self.heap = heap;
                    return;
                }
                if next > limit {
                    bounded_at = Some(next);
                    break;
                }
            }
            let Some((key, de)) = (if RESUMABLE { first_pruned.take().or_else(|| heap.pop()) } else { heap.pop() }) else {
                break;
            };
            if !RESUMABLE {
                if self.control.is_cancelled() {
                    self.stopped = Some(SearchStopped::Cancelled);
                    heap.clear();
                    self.heap = heap;
                    return;
                }
                if key > limit {
                    bounded_at = Some(key);
                    break;
                }
            }
            let d = self.state.cost(de);
            if key > d {
                continue;
            }
            let (l, t) = self.state.meta_of(de);
            self.stopped = work.settle(if RESUMABLE { logical_settled } else { self.settled });
            if self.stopped.is_some() {
                if LABELS {
                    self.frontier = key;
                }
                heap.clear();
                self.heap = heap;
                return;
            }
            if RESUMABLE && record_resume && !in_phase2 && t > within_seconds * cap.prune {
                snap_heap = Some(clone_oct(&mut heap));
                snap_first_pruned = Some((key, de));
                phase1_limit = limit;
                phase1_settled = logical_settled;
                in_phase2 = true;
            }
            self.settled += 1;
            if RESUMABLE {
                logical_settled += 1;
            }
            if LABELS && let Some(e) = &mut early {
                e.pending.remove(&de);
            }
            if let Some(targets) = &mut pending
                && targets.remove(&de)
                && targets.is_empty()
            {
                break;
            }
            if let Some(e) = &mut early {
                e.pending.remove(&de);
            }
            if let ForwardBound::Time(seconds) = bound
                && cap.at == INF
                && cap.factor < INF
            {
                if t > seconds {
                    cap.past += 1;
                } else {
                    cap.within += 1;
                }
                if cap.past >= cap.within {
                    cap.at = cap.factor * key;
                }
            }
            if let ForwardBound::Time(seconds) = bound
                && t > seconds * cap.prune
            {
                continue;
            }
            let record_rim = RESUMABLE && record_resume && !in_phase2;
            let (physical, side) = if SIDES {
                sides::decode(g, de)
            } else {
                (via.physical::<VIA>(de), sides::UNSIDED)
            };
            let v = g.tail(physical);
            let arcs = g.out_arcs(v);
            let ring = if SIDES && arcs.iter().any(|&a| sides::sided(g, a)) {
                Some(self.rings.at(g, m, v))
            } else {
                None
            };
            let j = if SIDES && ring.is_some() {
                arcs.iter().position(|&a| a == physical).unwrap()
            } else {
                0
            };
            // Every direction that arrives where this one starts.
            let zero_seed_uturn = self.zero_seed.is_some_and(|(zde, zl)| {
                physical == zde
                    && match &self.parents {
                        Some(p) => p.get(&de).copied().unwrap_or(NONE) == NONE,
                        None => l == zl,
                    }
            });
            for state in via.predecessors::<VIA>(if SIDES { physical } else { de }) {
                let arc = via.physical::<VIA>(state);
                if zero_seed_uturn && arc == physical ^ 1 {
                    continue;
                }
                if CAR && !self.active_car_ends.admits(g, arc) {
                    continue;
                }
                let i = if SIDES && ring.is_some() {
                    arcs.iter().position(|&a| a == arc ^ 1).unwrap()
                } else {
                    0
                };
                let (base_w, secs) = if paged { reader.weight_and_seconds(arc) } else { self.pairs.get(m, arc) };
                if !base_w.is_finite() {
                    continue;
                }
                for &os in if SIDES { sides::choices(g, arc) } else { &[sides::UNSIDED] } {
                    let state = if SIDES { sides::id(g, arc, os) } else { state };
                    let w = base_w * if SIDES { sides::factor(m, arc, os) } else { 1.0 };
                    if !w.is_finite() {
                        continue;
                    }
                    let prev_cost = self.state.cost(state);
                    if !SIDES && nonnegative_turns && matches!(bound, ForwardBound::Trip { .. }) && d + w >= prev_cost {
                        continue;
                    }
                    let turn = if SIDES {
                        ring.map_or_else(|| m.turn(arc, physical), |r| r.turn(g, m, sides::ArmMove::new(arc, os, physical, side), i, j))
                    } else {
                        m.turn(arc, physical)
                    };
                    if !turn.is_finite() {
                        continue;
                    }
                    let before = d + turn;
                    let nd = before + w;
                    let mut car_t_enter = None;
                    let within = match bound {
                        ForwardBound::Trip { .. } => nd < prev_cost && trip_within(g, m, &mut pot, g.tail(arc), origin, nd, limit),
                        ForwardBound::Time(seconds) => {
                            // As forward_time: every in-time route has an
                            // in-time part next to the finish; cover all of
                            // the next street that fits.
                            if nd.is_finite() {
                                if t <= seconds {
                                    let t_enter = if CAR {
                                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(arc, physical) } else { turn };
                                        let te = t + turn_secs;
                                        car_t_enter = Some(te);
                                        te
                                    } else {
                                        t
                                    };
                                    if t_enter <= seconds {
                                        let ts = time_share(secs, seconds - t_enter);
                                        limit = limit.max(before + w * ts);
                                        if record_rim && ts < 1.0 && nd > limit {
                                            limit_rim.push(LimitArc { before, w, t_enter, secs });
                                        }
                                    } else if record_rim && t_enter <= within_max && nd > limit {
                                        limit_rim.push(LimitArc { before, w, t_enter, secs });
                                    }
                                } else if record_rim && t <= within_max && nd > limit {
                                    let t_enter = if CAR {
                                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(arc, physical) } else { turn };
                                        let te = t + turn_secs;
                                        car_t_enter = Some(te);
                                        te
                                    } else {
                                        t
                                    };
                                    if t_enter <= within_max {
                                        limit_rim.push(LimitArc { before, w, t_enter, secs });
                                    }
                                }
                            }
                            nd < prev_cost
                        }
                    };
                    if within {
                        Self::copy_label(&mut self.seeds, de, state);
                        let nt = if CAR {
                            let t_enter = car_t_enter.unwrap_or_else(|| {
                                let turn_secs = if car_prefers_turns { m.car_turn_seconds(arc, physical) } else { turn };
                                t + turn_secs
                            });
                            t_enter + secs
                        } else {
                            t + secs
                        };
                        set_tree_state::<RESUMABLE>(
                            &mut self.state,
                            in_phase2,
                            &mut phase2_undo,
                            state,
                            (nd, l + g.edge_len((arc >> 1) as usize), nt),
                        );
                        if let Some(parents) = &mut self.parents {
                            parents.insert(state, de);
                        }
                        heap.push(nd, state);
                    }
                }
            }
        }
        drop(work);
        self.frontier = bounded_at.unwrap_or_else(|| {
            if RESUMABLE {
                first_pruned.map_or_else(|| heap.peek_key().unwrap_or(INF), |(k, _)| k)
            } else {
                heap.peek_key().unwrap_or(INF)
            }
        });
        if RESUMABLE {
            self.finish_within(
                heap,
                WithinFinish {
                    forward: false,
                    seconds: within_seconds,
                    max_seconds: within_max,
                    limit,
                    logical_settled,
                    in_phase2,
                    snap_heap,
                    first_pruned: if in_phase2 { snap_first_pruned } else { first_pruned },
                    phase1_limit,
                    phase1_settled,
                    limit_rim,
                    phase2_undo,
                },
            );
        } else {
            heap.clear();
            self.heap = heap;
        }
    }

    /// From the forward tree: (cost, metres, seconds) to reach a point on an
    /// edge, arriving at one of its ends and riding along it to the point.
    pub fn to_point(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<(f32, f32, f32)> {
        if LABELS {
            return self.labelled_point(g, m, s, false).map(|v| v.0);
        }
        if m.sided() {
            self.to_point_with::<false, true, false>(g, m, s)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.to_point_with::<true, false, true>(g, m, s)
            } else {
                self.to_point_with::<false, false, true>(g, m, s)
            }
        } else if m.has_via_bans() {
            self.to_point_with::<true, false, false>(g, m, s)
        } else {
            self.to_point_with::<false, false, false>(g, m, s)
        }
    }

    fn to_point_with<const VIA: bool, const SIDES: bool, const CAR: bool>(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<(f32, f32, f32)> {
        if SIDES {
            return self.sided_point(g, m, s, false);
        }
        let via = g.via_tables(CAR);
        let car_prefers_turns = CAR && (m.p.car_turn_extra != 0.0 || m.p.car_bend_extra != 0.0);
        let e = s.edge;
        let he = g.hot_edge(e as usize);
        let el = he.len;
        let mut best: Option<(f32, f32, f32)> = None;
        // Forward along it from edge_from, or back along it from edge_to.
        for (node, de, share) in [(he.from, e * 2, s.frac), (he.to, e * 2 + 1, 1.0 - s.frac)] {
            if CAR && !self.active_car_ends.admits(g, de) {
                continue;
            }
            let w = m.weight(de);
            if !w.is_finite() {
                continue;
            }
            // Through the point to de's end (from a start on this edge, or
            // ridden in from elsewhere): take back the part after the point.
            let mut secs = f32::NAN;
            for state in via.states::<VIA>(de) {
                let (reached, len_s, time_s) = self.state.get(state);
                let c = reached - portion(w, 1.0 - share);
                if c.is_finite() && c >= 0.0 && best.is_none_or(|b| c < b.0) {
                    if secs.is_nan() {
                        secs = m.seconds(de);
                    }
                    let len = (len_s - portion(el, 1.0 - share)).max(0.0);
                    best = Some((c, len, (time_s - portion(secs, 1.0 - share)).max(0.0)));
                }
            }
            for state in g.out_arcs(node).iter().flat_map(|&out| via.states::<VIA>(out ^ 1)) {
                let arr = via.physical::<VIA>(state);
                let (d, len_s, time_s) = self.state.get(state);
                if !d.is_finite() || via.next_state::<VIA>(state, de) == NONE {
                    continue;
                }
                let turn = m.turn(arr, de);
                let c = d + turn + portion(w, share);
                if c.is_finite() && best.is_none_or(|b| c < b.0) {
                    if secs.is_nan() {
                        secs = m.seconds(de);
                    }
                    let time = if CAR {
                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(arr, de) } else { turn };
                        (time_s + turn_secs) + portion(secs, share)
                    } else {
                        time_s + portion(secs, share)
                    };
                    best = Some((c, len_s + portion(el, share), time));
                }
            }
        }
        best
    }

    /// From the backward tree: (cost, metres, seconds) from a point on an edge
    /// to the target, riding along the edge from the point to one of its ends.
    pub fn from_point(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<(f32, f32, f32)> {
        if LABELS {
            return self.labelled_point(g, m, s, true).map(|v| v.0);
        }
        if m.sided() {
            self.cost_from_point::<false, true, false>(g, m, s)
        } else if m.is_car() {
            if m.has_via_bans() {
                self.cost_from_point::<true, false, true>(g, m, s)
            } else {
                self.cost_from_point::<false, false, true>(g, m, s)
            }
        } else if m.has_via_bans() {
            self.cost_from_point::<true, false, false>(g, m, s)
        } else {
            self.cost_from_point::<false, false, false>(g, m, s)
        }
    }

    fn cost_from_point<const VIA: bool, const SIDES: bool, const CAR: bool>(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<(f32, f32, f32)> {
        if SIDES {
            return self.sided_point(g, m, s, true);
        }
        let via = g.via_tables(CAR);
        let car_prefers_turns = CAR && (m.p.car_turn_extra != 0.0 || m.p.car_bend_extra != 0.0);
        let e = s.edge;
        let el = g.edge_len(e as usize);
        let mut best: Option<(f32, f32, f32)> = None;
        for (de, before) in [(e * 2, s.frac), (e * 2 + 1, 1.0 - s.frac)] {
            if CAR && !self.active_car_ends.admits(g, de) {
                continue;
            }
            let w = m.weight(de);
            if !w.is_finite() {
                continue;
            }
            let d = self.get(de);
            if d.is_finite() {
                // dist[de] counts all of de, or only its prefix when the
                // destination is on this edge. Subtract what isn't ridden.
                let c = d - portion(w, before);
                if c >= 0.0 && best.is_none_or(|b| c < b.0) {
                    best = Some((
                        c,
                        (self.len(de) - portion(el, before)).max(0.0),
                        (self.time(de) - portion(m.seconds(de), before)).max(0.0),
                    ));
                }
            }
            // A destination earlier on this direction needs a trip around
            // the block. Its cheap seeded prefix hides that longer arrival
            // in dist[de], so also try leaving through the far junction.
            for &next in g.out_arcs(g.head(de)) {
                let state = via.next_state::<VIA>(de, next);
                if state == NONE {
                    continue;
                }
                let d = self.get(state);
                if !d.is_finite() {
                    continue;
                }
                let share = 1.0 - before;
                let turn = m.turn(de, next);
                let c = portion(w, share) + turn + d;
                if c.is_finite() && best.is_none_or(|b| c < b.0) {
                    let time = if CAR {
                        let turn_secs = if car_prefers_turns { m.car_turn_seconds(de, next) } else { turn };
                        (portion(m.seconds(de), share) + turn_secs) + self.time(state)
                    } else {
                        portion(m.seconds(de), share) + self.time(state)
                    };
                    best = Some((c, portion(el, share) + self.len(state), time));
                }
            }
        }
        best
    }
}

impl TreeSearch<false> {
    /// Like `forward_within`, retaining the exact pre-prune frontier so
    /// `widen_within` can raise `seconds` up to `max_seconds` without
    /// re-settling directions already finalized before the first time prune.
    pub fn forward_within_resumable(&mut self, g: &Graph, m: &Metric, src: &Snap, seconds: f32, max_seconds: f32, budget: usize) {
        let max_seconds = max_seconds.max(seconds);
        let seed = [Seed::zero(*src)];
        let car_ends = self.take_car_ends(m, &seed, true);
        let spec = ForwardSpec {
            bound: ForwardBound::Time(seconds),
            pending: None,
            early: None,
            cap: Cap::within(budget),
            pot_target: None,
        };
        if max_seconds > seconds {
            self.forward_bounded_with_ends_resumable(g, m, &seed, spec, car_ends, max_seconds);
        } else {
            self.forward_bounded_with_ends(g, m, &seed, spec, car_ends);
        }
    }

    /// Like `backward_within`, retaining the exact pre-prune frontier so
    /// `widen_within` can raise `seconds` up to `max_seconds`.
    pub fn backward_within_resumable(&mut self, g: &Graph, m: &Metric, dst: &Snap, seconds: f32, max_seconds: f32, budget: usize) {
        let max_seconds = max_seconds.max(seconds);
        let seed = [Seed::zero(*dst)];
        let car_ends = self.take_car_ends(m, &seed, false);
        let bound = ForwardBound::Time(seconds);
        let cap = Cap::within(budget);
        if max_seconds > seconds {
            self.backward_bounded_with_ends_resumable(g, m, &seed, bound, cap, car_ends, max_seconds);
        } else {
            self.backward_bounded_with_ends(g, m, &seed, bound, cap, car_ends, None);
        }
    }

    /// Widen a resumable `forward_within_resumable` or `backward_within_resumable`
    /// search to a larger time bound `seconds <= max_seconds` (with total logical
    /// settle cap `budget`), producing bit-for-bit identical tree state to a fresh
    /// `forward_within` / `backward_within` at `seconds`.
    ///
    /// `self.settled` records only the new directions settled during this call
    /// (the work charged to `self.control` by this widening step).
    pub fn widen_within(&mut self, g: &Graph, m: &Metric, seconds: f32, budget: usize) {
        self.settled = 0;
        let Some(resume) = self.within_resume.take() else {
            return;
        };
        let WithinResume {
            forward,
            seconds: prev_seconds,
            max_seconds,
            heap,
            first_pruned,
            mut limit,
            settled: logical_settled,
            limit_rim,
            phase2_undo,
        } = *resume;
        assert!(
            seconds >= prev_seconds && seconds <= max_seconds,
            "widen_within seconds ({seconds}) must lie in [{prev_seconds}, {max_seconds}]"
        );
        self.stopped = self.control.stop(0);
        if self.stopped.is_some() {
            return;
        }
        for (id, oc, ol, ot) in phase2_undo.into_iter().rev() {
            if oc < INF {
                self.state.set(id, (oc, ol, ot));
            } else {
                self.state.cost.set(id, INF);
            }
        }
        let record_next = max_seconds > seconds;
        let mut next_rim = if record_next { Vec::with_capacity(limit_rim.len()) } else { Vec::new() };
        for arc in limit_rim {
            if arc.t_enter <= seconds {
                let ts = time_share(arc.secs, seconds - arc.t_enter);
                limit = limit.max(arc.before + arc.w * ts);
                if record_next && ts < 1.0 && arc.before + arc.w > limit {
                    next_rim.push(arc);
                }
            } else if record_next && arc.before + arc.w > limit {
                next_rim.push(arc);
            }
        }
        let bound = ForwardBound::Time(seconds);
        let cap = Cap::within(budget);
        let within = WithinRun {
            max_seconds,
            logical_settled,
            first_pruned,
            limit_rim: next_rim,
        };
        let paused = Paused {
            heap,
            limit,
            bound,
            pending: None,
            cap,
            forward,
        };
        if forward {
            self.run_dispatch_resumable(g, m, paused, within);
        } else {
            self.run_backward_dispatch_resumable(g, m, paused, within);
        }
    }
}

impl TreeSearch<true> {
    /// Conservative finality proof for a forward labelled point after a work stop.
    pub fn point_is_final(&self, g: &Graph, m: &Metric, s: &Snap) -> bool {
        m.nonnegative_turns() && self.to_point(g, m, s).is_some_and(|v| v.0 < self.frontier)
    }

    /// Cost-ordered, time-bounded tree from many seeds. Costs and seconds must
    /// be finite and nonnegative. An empty seed list produces an empty tree.
    /// Targets, when supplied, pause the search once their answers are final;
    /// `resume` continues it. The time bound includes each seed's initial time.
    /// A seed already past the bound still reports its own initial states;
    /// callers must filter returned states and points by their seconds.
    /// Seeds initialize states in input order, so the first seed wins an exact
    /// cost tie there. Later arrivals replace labels only on strict improvement.
    pub fn forward_seeds(&mut self, g: &Graph, m: &Metric, seeds: &[Seed], seconds: f32, budget: usize, targets: Option<&[Snap]>) {
        Self::validate(seeds);
        let car_ends = self.take_car_ends(m, seeds, true);
        let early = targets.map(|targets| Early {
            pending: seeds.iter().flat_map(|s| self.target_states(g, m, &s.snap, targets, &car_ends)).collect(),
            open: targets.to_vec(),
            finality: m.nonnegative_turns(),
            countdown: FINAL_CHECK_FIRST,
            interval: FINAL_CHECK_FIRST,
            start: NONE,
        });
        let spec = ForwardSpec {
            bound: ForwardBound::Time(seconds),
            pending: None,
            early,
            cap: Cap::within(budget),
            pot_target: None,
        };
        self.forward_bounded_with_ends(g, m, seeds, spec, car_ends);
    }

    /// Mirror of `forward_seeds`, into many destinations with accumulated costs.
    /// The same time-filtering and initial-state tie rules apply.
    pub fn backward_seeds(&mut self, g: &Graph, m: &Metric, seeds: &[Seed], seconds: f32, budget: usize) {
        Self::validate(seeds);
        let car_ends = self.take_car_ends(m, seeds, false);
        let bound = ForwardBound::Time(seconds);
        let cap = Cap::within(budget);
        self.backward_bounded_with_ends(g, m, seeds, bound, cap, car_ends, None);
    }

    fn validate(seeds: &[Seed]) {
        assert!(
            seeds
                .iter()
                .all(|s| s.cost.is_finite() && s.cost >= 0.0 && s.seconds.is_finite() && s.seconds >= 0.0),
            "seed costs and seconds must be finite and nonnegative"
        );
    }

    /// Winning label for a reached state, including tentative frontier states.
    /// On exact cost ties this can differ from a point query's label: state
    /// arrivals and point candidates are considered in different orders.
    pub fn label(&self, state: u32) -> Option<u32> {
        let data = self.seeds.as_ref()?;
        let index = data.labels.get(state).0;
        (index != NONE && self.get(state).is_finite()).then(|| data.seeds[index as usize].label)
    }

    /// Cost, metres, seconds and winning label at a point in a forward tree.
    /// Filter by seconds to enforce the time bound. Exact ties retain the first
    /// point candidate, whose label can differ from `label(state)`.
    pub fn to_point_labelled(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<((f32, f32, f32), u32)> {
        self.labelled_point(g, m, s, false)
    }

    /// Cost, metres, seconds and winning label at a point in a backward tree.
    /// Time filtering and exact ties behave as in `to_point_labelled`.
    pub fn from_point_labelled(&self, g: &Graph, m: &Metric, s: &Snap) -> Option<((f32, f32, f32), u32)> {
        self.labelled_point(g, m, s, true)
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

#[cfg(test)]
mod tree_via_tests {
    use super::*;
    use crate::car::CarWay;
    use crate::cost::Params;
    use crate::kinds::{N_CAR_BAN, N_VIA_BAN};
    use crate::test_support::{Network, at};

    fn car_and_bike_via_graph(with_bike_ban: bool) -> Graph {
        // 0 -e0- 1 -e1- 2 -e2- 3 eastward, plus a detour 1 -e3- 4 -e4- 2.
        let mut net = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [15_000, 8_000]]);
        for &(a, b) in &[(0, 1), (1, 2), (2, 3), (1, 4), (4, 2)] {
            net.edge(a, b);
        }
        let mut g = net.build();
        g.car_ways = vec![
            CarWay {
                fwd: 40,
                bwd: 40,
                flags: 0,
                _pad: 0,
            };
            g.n_ways()
        ]
        .leak();

        let mut flags = g.node_flags.to_vec();
        // Car cannot ride e0 -> e1 -> e2 (dirs 0 -> 2 -> 4).
        let car_ex = crate::via_bans::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        for v in car_ex.junctions {
            flags[v as usize] |= u32::from(N_CAR_BAN);
        }
        g.car_via_states = car_ex.states.leak();
        g.car_via_turns = car_ex.turns.leak();
        g.car_via_back = car_ex.back.leak();
        g.car_via_clones = car_ex.clones.leak();

        if with_bike_ban {
            // Bike cannot ride e0 -> e3 -> e4 (dirs 0 -> 6 -> 8).
            let bike_ex = crate::via_bans::expand(&[vec![0, 6, 8]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
            for v in bike_ex.junctions {
                flags[v as usize] |= u32::from(N_VIA_BAN);
            }
            g.via_states = bike_ex.states.leak();
            g.via_turns = bike_ex.turns.leak();
            g.via_back = bike_ex.back.leak();
            g.via_clones = bike_ex.clones.leak();
        }
        g.node_flags = flags.leak();
        g
    }

    #[test]
    fn tree_search_selects_car_via_tables_independently_of_bike() {
        for with_bike_ban in [false, true] {
            let g = car_and_bike_via_graph(with_bike_ban);
            let car = Metric::cached(&g, Params::builtin("car", None).unwrap());
            let bike = Metric::cached(&g, Params::builtin("safer", None).unwrap());
            let foot = Metric::cached(&g, Params::builtin("walk-direct", None).unwrap());

            let src = at(&g, 0, 0.5);
            let dst = at(&g, 2, 0.5);
            let straight_len = 0.5 * g.edge_len(0) + g.edge_len(1) + 0.5 * g.edge_len(2);
            let detour_len = 0.5 * g.edge_len(0) + g.edge_len(3) + g.edge_len(4) + 0.5 * g.edge_len(2);
            assert!(detour_len > straight_len + 10.0);

            // Forward tree + widen/resume.
            let mut fwd = Tree::new(&g);
            fwd.forward_time(&g, &car, &src, 600.0);
            let (_, len, _) = fwd.to_point(&g, &car, &dst).unwrap();
            assert!((len - detour_len).abs() < 1e-3, "car forward must take detour ({len} vs {detour_len})");

            let mut reach = Tree::new(&g);
            let mid = at(&g, 1, 0.5);
            if reach.forward_time_reach(&g, &car, &src, 600.0, &[mid], &[dst]) {
                reach.resume(&g, &car);
            }
            let (_, len, _) = reach.to_point(&g, &car, &dst).unwrap();
            assert!((len - detour_len).abs() < 1e-3, "car reach+resume must take detour ({len} vs {detour_len})");

            let mut capped = Tree::new(&g);
            capped.forward_time_capped(&g, &car, &src, 600.0, 1.0, 1);
            if !capped.finished() {
                capped.widen(&g, &car, 100.0, usize::MAX);
            }
            let (_, len, _) = capped.to_point(&g, &car, &dst).unwrap();
            assert!((len - detour_len).abs() < 1e-3, "car widen must take detour ({len} vs {detour_len})");

            // Backward tree.
            let mut bwd = Tree::new(&g);
            bwd.backward_time(&g, &car, &dst, 600.0, INF);
            let (_, len, _) = bwd.from_point(&g, &car, &src).unwrap();
            assert!((len - detour_len).abs() < 1e-3, "car backward must take detour ({len} vs {detour_len})");

            // Labelled seed trees (forward & backward).
            let mut sfwd = SeedTree::new(&g);
            sfwd.forward_seeds(
                &g,
                &car,
                &[Seed {
                    snap: src,
                    cost: 0.0,
                    seconds: 0.0,
                    label: 1,
                }],
                600.0,
                usize::MAX,
                None,
            );
            let expected_fwd_seed_len = 0.5 * g.edge_len(0) + g.edge_len(3) + g.edge_len(4) + g.edge_len(2);
            let (_, len, _) = sfwd.state.get(4);
            assert_eq!(sfwd.label(4), Some(1));
            assert!(
                (len - expected_fwd_seed_len).abs() < 1e-3,
                "car forward_seeds must take detour ({len} vs {expected_fwd_seed_len})"
            );
            let (_, fwd_len, fwd_time) = fwd.to_point(&g, &car, &dst).unwrap();
            let (_, sfwd_len, sfwd_time) = sfwd.to_point(&g, &car, &dst).unwrap();
            assert!(
                (sfwd_len - fwd_len).abs() < 1e-3,
                "car SeedTree::to_point len mismatch ({sfwd_len} vs {fwd_len})"
            );
            assert!(
                (sfwd_time - fwd_time).abs() < 1e-3,
                "car SeedTree::to_point time mismatch ({sfwd_time} vs {fwd_time})"
            );

            let mut sbwd = SeedTree::new(&g);
            sbwd.backward_seeds(
                &g,
                &car,
                &[Seed {
                    snap: dst,
                    cost: 0.0,
                    seconds: 0.0,
                    label: 2,
                }],
                600.0,
                usize::MAX,
            );
            let expected_bwd_seed_len = g.edge_len(0) + g.edge_len(3) + g.edge_len(4) + 0.5 * g.edge_len(2);
            let (_, len, _) = sbwd.state.get(0);
            assert_eq!(sbwd.label(0), Some(2));
            assert!(
                (len - expected_bwd_seed_len).abs() < 1e-3,
                "car backward_seeds must take detour ({len} vs {expected_bwd_seed_len})"
            );
            let (_, bwd_len, bwd_time) = bwd.from_point(&g, &car, &src).unwrap();
            let (_, sbwd_len, sbwd_time) = sbwd.from_point(&g, &car, &src).unwrap();
            assert!(
                (sbwd_len - bwd_len).abs() < 1e-3,
                "car SeedTree::from_point len mismatch ({sbwd_len} vs {bwd_len})"
            );
            assert!(
                (sbwd_time - bwd_time).abs() < 1e-3,
                "car SeedTree::from_point time mismatch ({sbwd_time} vs {bwd_time})"
            );

            // Bike and foot ignore car via-bans and take the straight route.
            fwd.forward_time(&g, &bike, &src, 600.0);
            let (_, len, _) = fwd.to_point(&g, &bike, &dst).unwrap();
            assert!((len - straight_len).abs() < 1e-3, "bike must take straight path ({len} vs {straight_len})");

            fwd.forward_time(&g, &foot, &src, 600.0);
            let (_, len, _) = fwd.to_point(&g, &foot, &dst).unwrap();
            assert!((len - straight_len).abs() < 1e-3, "foot must take straight path ({len} vs {straight_len})");
        }
    }
}
