//! A route search's stages (#135): one search over (direction, how many of a
//! leg's pass-by points the way to it has passed). An ordinary search has one
//! stage and keeps the search's own labels and queue entries, so its code is
//! the same as before stages existed; a search past points (`crate::pass`)
//! has a label per stage and an entry that carries it.

use super::{Item, Pages};
use crate::cost::INF;
use crate::graph::{Graph, NONE};
use crate::hierarchy::Estimate;
use crate::search::Snap;
use std::cmp::Ordering;

/// A search state's stage, and the queue entry that carries it.
pub(crate) trait Stage: Copy + PartialEq + Default {
    type Entry: Ord + Copy + super::heap::Keyed;
    fn entry(key: f32, d: f32, de: u32, stage: Self) -> Self::Entry;
    /// (key, cost so far, state, stage).
    fn parts(entry: Self::Entry) -> (f32, f32, u32, Self);
    /// How many points a route at this stage has passed.
    fn index(self) -> usize;
}

/// An ordinary search: one stage, the search's own entries.
impl Stage for () {
    type Entry = Item;
    #[inline(always)]
    fn entry(key: f32, d: f32, de: u32, _: ()) -> Item {
        Item { key, d, de }
    }
    #[inline(always)]
    fn parts(e: Item) -> (f32, f32, u32, ()) {
        (e.key, e.d, e.de, ())
    }
    #[inline(always)]
    fn index(self) -> usize {
        0
    }
}

#[derive(Clone, Copy)]
pub(crate) struct StagedItem {
    key: f32,
    d: f32,
    de: u32,
    stage: u8,
}
impl PartialEq for StagedItem {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}
impl Eq for StagedItem {}
impl PartialOrd for StagedItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl super::heap::Keyed for StagedItem {
    #[inline]
    fn key(&self) -> f32 {
        self.key
    }
}

impl Ord for StagedItem {
    fn cmp(&self, o: &Self) -> Ordering {
        // A min-heap on key, as `Item`.
        o.key.partial_cmp(&self.key).unwrap_or(Ordering::Equal)
    }
}

/// Up to 255 points a leg (the server takes 10 a request).
impl Stage for u8 {
    type Entry = StagedItem;
    #[inline]
    fn entry(key: f32, d: f32, de: u32, stage: u8) -> StagedItem {
        StagedItem { key, d, de, stage }
    }
    #[inline]
    fn parts(e: StagedItem) -> (f32, f32, u32, u8) {
        (e.key, e.d, e.de, e.stage)
    }
    #[inline]
    fn index(self) -> usize {
        self as usize
    }
}

/// Each search state's cost so far and where it came from, by stage.
pub(crate) trait Labels<S> {
    /// Room for states up to `n`.
    fn grow(&mut self, n: usize);
    /// A new search: every state reads as unreached.
    fn clear_all(&mut self);
    fn cost(&self, id: u32, s: S) -> f32;
    fn put(&mut self, id: u32, s: S, d: f32, from: u32, from_stage: S);
    fn parent(&self, id: u32, s: S) -> (u32, S);
}

/// An ordinary search's labels: the search's own pages, as they were.
impl Labels<()> for Pages<(f32, u32)> {
    #[inline(always)]
    fn grow(&mut self, n: usize) {
        self.ensure(n)
    }
    #[inline(always)]
    fn clear_all(&mut self) {
        self.reset()
    }
    #[inline(always)]
    fn cost(&self, id: u32, _: ()) -> f32 {
        self.get(id).0
    }
    #[inline(always)]
    fn put(&mut self, id: u32, _: (), d: f32, from: u32, _: ()) {
        self.set(id, (d, from))
    }
    #[inline(always)]
    fn parent(&self, id: u32, _: ()) -> (u32, ()) {
        (self.get(id).1, ())
    }
}

/// A staged search's labels: pages per stage, made as the search reaches
/// it and dropped with the search (they're never pooled), each label with
/// its predecessor's stage.
pub(crate) struct StagedLabels {
    n: usize,
    pages: Vec<Pages<(f32, u32, u8)>>,
}

impl StagedLabels {
    pub(crate) fn new(n: usize) -> Self {
        Self { n, pages: Vec::new() }
    }
}

impl Labels<u8> for StagedLabels {
    fn grow(&mut self, n: usize) {
        self.n = self.n.max(n);
        for p in &mut self.pages {
            p.ensure(n);
        }
    }
    fn clear_all(&mut self) {
        self.pages.clear();
    }
    #[inline]
    fn cost(&self, id: u32, s: u8) -> f32 {
        self.pages.get(s as usize).map_or(INF, |p| p.get(id).0)
    }
    #[inline]
    fn put(&mut self, id: u32, s: u8, d: f32, from: u32, from_stage: u8) {
        while self.pages.len() <= s as usize {
            let mut p = Pages::new(self.n, (INF, NONE, 0));
            p.reset();
            self.pages.push(p);
        }
        self.pages[s as usize].set(id, (d, from, from_stage));
    }
    #[inline]
    fn parent(&self, id: u32, s: u8) -> (u32, u8) {
        let (_, from, stage) = self.pages[s as usize].get(id);
        (from, stage)
    }
}

/// What a leg must pass on the way, as the search reads it: the stage after
/// riding part of a stretch, whether a stage may finish, and a lower bound
/// on the cost still to go at a stage, beside the search's own.
pub(crate) trait Machine {
    type S: Stage;
    const STAGED: bool;
    /// The stage after riding `de` from share `lo` to share `hi` of its
    /// stretch (as `Snap::frac` counts, from the stretch's first junction).
    fn after(&self, s: Self::S, de: u32, lo: f64, hi: f64) -> Self::S;
    /// Whether a route at this stage may finish.
    fn done(&self, s: Self::S) -> bool;
    /// Whether the search may ride `de` at all.
    fn allows(&self, de: u32) -> bool;
    /// A lower bound on the cost from junction `v` to the finish at stage
    /// `s`, given the least a metre costs (`Metric::min_per_m`).
    fn bound(&self, s: Self::S, g: &Graph, v: u32, per_m: f32) -> f32;
    /// Before a search: `h` is its own lower bound from a junction to the
    /// finish, and `estimate` the hierarchy's it has, if any.
    fn prepare(&self, g: &Graph, dst: &Snap, per_m: f32, h: &dyn Fn(u32) -> f32, estimate: Option<&Estimate>);
}

/// An ordinary search: nothing to pass.
pub(crate) struct Plain;

impl Machine for Plain {
    type S = ();
    const STAGED: bool = false;
    #[inline(always)]
    fn after(&self, _: (), _: u32, _: f64, _: f64) {}
    #[inline(always)]
    fn done(&self, _: ()) -> bool {
        true
    }
    #[inline(always)]
    fn allows(&self, _: u32) -> bool {
        true
    }
    #[inline(always)]
    fn bound(&self, _: (), _: &Graph, _: u32, _: f32) -> f32 {
        0.0
    }
    #[inline(always)]
    fn prepare(&self, _: &Graph, _: &Snap, _: f32, _: &dyn Fn(u32) -> f32, _: Option<&Estimate>) {}
}
