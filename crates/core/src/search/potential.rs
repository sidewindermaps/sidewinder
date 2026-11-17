//! The estimate from a customized junction hierarchy (#87, milestone 1b;
//! Strasser and Zeitz's CCH-potentials, node-based): the cheapest way on to
//! the finish over stretches alone, worked out lazily for each junction the
//! search reaches.
//!
//! Once per leg, `prepare` searches down from the finish's junctions along
//! the elimination tree: every ancestor of either gets the cheapest way
//! down to it. Then `get` gives a junction's potential, the least over its
//! ancestors of the way up to one plus that one's way down, memoized; a
//! junction's upper neighbours are all its ancestors, so walking its chain
//! of parents to the first junction already known, then back down, fills
//! in everything it needs.
//!
//! Scratch is kept in stamped pages by rank, as the search's own state is:
//! a leg touches the top of the tree and the cells it passes through.

use super::Pages;
use crate::cost::INF;
use crate::graph::NONE;
use crate::hierarchy::customize::{Potentials, add_down};

/// A search's scratch for the potential: reused leg after leg.
pub struct Query {
    /// The cheapest way down from an ancestor of the finish to it; NaN for
    /// a junction that isn't one.
    down: Pages<f32>,
    /// Potentials worked out this leg; NaN for those not yet.
    pot: Pages<f32>,
    chain: Vec<u32>,
    /// Junctions whose potential this leg worked out, and the tree's
    /// ancestors the finish's search went through.
    pub evaluated: usize,
    pub ancestors: usize,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            down: Pages::new(0, f32::NAN),
            pot: Pages::new(0, f32::NAN),
            chain: Vec::new(),
            evaluated: 0,
            ancestors: 0,
        }
    }
}

impl Query {
    /// A new leg: the finish is reached from each `(junction, cost)` seed.
    pub fn prepare(&mut self, p: &Potentials, seeds: &[(u32, f32)]) {
        let h = &*p.topology;
        let n = h.n_states();
        self.down.ensure(n);
        self.pot.ensure(n);
        self.down.reset();
        self.pot.reset();
        let mut chain = std::mem::take(&mut self.chain);
        chain.clear();
        for &(v, cost) in seeds {
            let r = h.rank[v as usize];
            let mut x = r;
            while x != NONE && self.down.get(x).is_nan() {
                self.down.set(x, INF);
                chain.push(x);
                x = h.parent[x as usize];
            }
            if cost < self.down.get(r) {
                self.down.set(r, cost);
            }
        }
        // Up the tree in rank order: each ancestor's way down passes its
        // lower neighbours, all of them done by then.
        chain.sort_unstable();
        self.ancestors = chain.len();
        self.evaluated = 0;
        for &x in &chain {
            let b = self.down.get(x);
            if b == INF {
                continue;
            }
            let first = h.up_first[x as usize] as usize;
            for (i, &y) in h.up(x).iter().enumerate() {
                let c = add_down(b, p.down.get(first + i));
                if c < self.down.get(y) {
                    self.down.set(y, c);
                }
            }
        }
        self.chain = chain;
    }

    /// The least a way on from junction `v` to the finish costs, turns left
    /// out: INF where there is none.
    pub fn get(&mut self, p: &Potentials, v: u32) -> f32 {
        let h = &*p.topology;
        let r = h.rank[v as usize];
        let known = self.pot.get(r);
        if !known.is_nan() {
            return known;
        }
        let mut chain = std::mem::take(&mut self.chain);
        chain.clear();
        let mut x = r;
        while x != NONE && self.pot.get(x).is_nan() {
            chain.push(x);
            x = h.parent[x as usize];
        }
        while let Some(x) = chain.pop() {
            let b = self.down.get(x);
            let mut best = if b.is_nan() { INF } else { b };
            let first = h.up_first[x as usize] as usize;
            for (i, &y) in h.up(x).iter().enumerate() {
                best = best.min(add_down(p.up.get(first + i), self.pot.get(y)));
            }
            self.pot.set(x, best);
            self.evaluated += 1;
        }
        self.chain = chain;
        self.pot.get(r)
    }

    /// Bytes of scratch held.
    pub fn bytes(&self) -> usize {
        self.down.bytes() + self.pot.bytes() + self.chain.capacity() * 4
    }
}
