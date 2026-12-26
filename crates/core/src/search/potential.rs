//! The estimate from a customized junction hierarchy (Strasser and Zeitz's
//! CCH-potentials, node-based): the cheapest way on to the finish over
//! stretches alone, worked out lazily for each junction the search reaches.
//!
//! Once per leg, `prepare` searches down from the finish's junctions along
//! the elimination tree: every ancestor of either gets the cheapest way
//! down to it. Then `get` gives a junction's potential, the least over its
//! ancestors of the way up to one plus that one's way down, memoized; a
//! junction's upper neighbours are all its ancestors, so walking its chain
//! of parents to the first junction already known, then back down, fills
//! in everything it needs.
//!
//! `prepare_bounded` does the same under a cutoff `T` worked out from the
//! start: it searches up from the start's junctions too, and once the
//! two searches meet at cost `mu` (the start's potential, or more), `T` is
//! `mu * scale + extra`. No way down at `T` or more is carried further up,
//! and every junction above the highest one with a way down under `T` reads
//! as `T`, so a short trip's `get` stops near where the two met instead of
//! climbing to the tree's root and back. A potential under `T` is exactly
//! what `prepare` gives (every part of its way costs less, and none is cut
//! off); any other is `T`: `get` gives `min(T, potential)`, still a lower
//! bound, and the search widens once to `prepare` before it could matter.
//!
//! Scratch is kept in stamped pages by rank, as the search's own state is:
//! a leg touches the top of the tree and the cells it passes through. The
//! ways down and up are written only for the ancestors a leg goes through,
//! so the next leg sets just those back rather than emptying their pages.

use super::{MAX_BYTES_KEPT, Pages};
use crate::cost::INF;
use crate::graph::NONE;
use crate::hierarchy::Hierarchy;
use crate::hierarchy::customize::{Potentials, add_down};
use crate::hierarchy::weights::{self, ArcWeights};

/// A search's scratch for the potential: reused leg after leg.
pub struct Query {
    /// The cheapest way down from an ancestor of the finish to it; NaN for
    /// a junction that isn't one.
    down: Pages<f32>,
    /// The cheapest way up from the start to an ancestor of it, for
    /// `prepare_bounded`; NaN for a junction that isn't one.
    up: Pages<f32>,
    /// Potentials worked out this leg; NaN for those not yet.
    pot: Pages<f32>,
    chain: Vec<u32>,
    /// The ancestors the last `prepare` wrote in `down` or `up`, by rank.
    touched: Vec<u32>,
    /// What a potential of `cutoff` or more reads as: INF unbounded.
    cutoff: f32,
    /// Ranks from here up all read as `cutoff` (`NONE` unbounded): none
    /// has a way down under it.
    limit: u32,
    /// Junctions whose potential this leg worked out, and the tree's
    /// ancestors the finish's search went through.
    pub evaluated: usize,
    pub ancestors: usize,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            down: Pages::new(0, f32::NAN),
            up: Pages::new(0, f32::NAN),
            pot: Pages::new(0, f32::NAN),
            chain: Vec::new(),
            touched: Vec::new(),
            cutoff: INF,
            limit: NONE,
            evaluated: 0,
            ancestors: 0,
        }
    }
}

/// An arc's weight as stored, read without asking which way it's stored
/// arc by arc: None for no way at all.
trait Code: Copy {
    fn weight(self) -> Option<f32>;
    /// The weight, INF for no way, without a branch.
    fn cost(self) -> f32;
}

impl Code for u16 {
    #[inline(always)]
    fn weight(self) -> Option<f32> {
        (self != weights::NO_WAY).then(|| weights::decode(self))
    }
    #[inline(always)]
    fn cost(self) -> f32 {
        weights::decode_select(self)
    }
}

impl Code for f32 {
    #[inline(always)]
    fn weight(self) -> Option<f32> {
        self.is_finite().then_some(self)
    }
    #[inline(always)]
    fn cost(self) -> f32 {
        self
    }
}

/// Carries `x`'s cost `b` over its upward arcs, weighed by `w`, into
/// `cost`: where it's cheaper there.
#[inline(always)]
fn relax<W: Code>(cost: &mut Pages<f32>, h: &Hierarchy, w: &[W], x: u32, b: f32) {
    let first = h.up_first[x as usize] as usize;
    let ups = h.up(x);
    for (&y, &c) in ups.iter().zip(&w[first..first + ups.len()]) {
        if let Some(c) = c.weight() {
            let c = add_down(b, c);
            if c < cost.get(y) {
                cost.set(y, c);
            }
        }
    }
}

/// Carries `x`'s cost `b` over its upward arcs, weighed by a per-arc mix of
/// two u16 arrays, into `cost`.
#[inline(always)]
fn relax_mix2(cost: &mut Pages<f32>, h: &Hierarchy, w: [&[u16]; 2], coeff: [f32; 2], x: u32, b: f32) {
    let first = h.up_first[x as usize] as usize;
    let ups = h.up(x);
    let end = first + ups.len();
    for ((&y, &a0), &a1) in ups.iter().zip(&w[0][first..end]).zip(&w[1][first..end]) {
        if a0 != weights::NO_WAY && a1 != weights::NO_WAY {
            let c = add_down(b, weights::mix2(a0, a1, coeff));
            if c < cost.get(y) {
                cost.set(y, c);
            }
        }
    }
}

/// `relax` with each arc's weight read from `w`, stored either way.
#[inline(always)]
fn relax_by(cost: &mut Pages<f32>, h: &Hierarchy, w: &ArcWeights, x: u32, b: f32) {
    match w {
        ArcWeights::U16(w) => relax(cost, h, w, x, b),
        ArcWeights::F32(w) => relax(cost, h, w, x, b),
        ArcWeights::Mix2([w0, w1], c) => relax_mix2(cost, h, [w0, w1], *c, x, b),
    }
}

/// Every potential on `chain`, from its top down, weighed by a per-arc mix of
/// two u16 arrays (`ArcWeights::Mix2`).
fn fill_mix2(pot: &mut Pages<f32>, down: &Pages<f32>, h: &Hierarchy, mix: ([&[u16]; 2], [f32; 2]), chain: &mut Vec<u32>, cutoff: f32, limit: u32) {
    let ([w0, w1], coeff) = mix;
    while let Some(x) = chain.pop() {
        let b = down.get(x);
        let mut best = if b.is_nan() { cutoff } else { b.min(cutoff) };
        let first = h.up_first[x as usize] as usize;
        let ups = h.up(x);
        let end = first + ups.len();
        for ((&y, &a0), &a1) in ups.iter().zip(&w0[first..end]).zip(&w1[first..end]) {
            if y >= limit {
                break;
            }
            best = best.min(add_down(weights::mix2(a0, a1, coeff), pot.get(y)));
        }
        pot.set(x, best);
    }
}

/// Every potential on `chain`, from its top down (each junction's upper
/// neighbours are known by then), weighed by `w`: the cheapest of its own
/// way down and its ways up to an upper neighbour and on, none above
/// `cutoff`, and from ranks `limit` and up nothing under it.
fn fill<W: Code>(pot: &mut Pages<f32>, down: &Pages<f32>, h: &Hierarchy, w: &[W], chain: &mut Vec<u32>, cutoff: f32, limit: u32) {
    while let Some(x) = chain.pop() {
        let b = down.get(x);
        let mut best = if b.is_nan() { cutoff } else { b.min(cutoff) };
        let first = h.up_first[x as usize] as usize;
        let ups = h.up(x);
        // Upper neighbours rise by rank: past `limit`, every one is `cutoff`
        // or more on top of its arc's weight.
        for (&y, &c) in ups.iter().zip(&w[first..first + ups.len()]) {
            if y >= limit {
                break;
            }
            // No way at all is INF, which changes nothing: cheaper than a
            // branch on it, as one-way streets and pruned weights (a quarter of
            // the directions) have no way at no pattern a branch could learn,
            // and the upper neighbours' potentials were just worked out (in
            // cache).
            best = best.min(add_down(c.cost(), pot.get(y)));
        }
        pot.set(x, best);
    }
}

impl Query {
    /// A new leg on `h`: last leg's ancestors forgotten, no potential known.
    fn start(&mut self, h: &Hierarchy) {
        let n = h.n_states();
        self.down.ensure(n);
        self.up.ensure(n);
        self.pot.ensure(n);
        if self.down.bytes() + self.up.bytes() > MAX_BYTES_KEPT {
            self.down.release();
            self.up.release();
        } else {
            for &x in &self.touched {
                for cost in [&mut self.down, &mut self.up] {
                    if !cost.get(x).is_nan() {
                        cost.set(x, f32::NAN);
                    }
                }
            }
        }
        self.touched.clear();
        self.pot.reset();
        self.evaluated = 0;
    }

    /// Each seed's ancestors marked in `down` (INF), with the seed's cost;
    /// those new to `touched` added to it.
    fn mark_down(&mut self, h: &Hierarchy, seeds: &[(u32, f32)]) {
        for &(v, cost) in seeds {
            let r = h.rank[v as usize];
            let mut x = r;
            while x != NONE && self.down.get(x).is_nan() {
                self.down.set(x, INF);
                if self.up.get(x).is_nan() {
                    self.touched.push(x);
                }
                x = h.parent[x as usize];
            }
            if cost < self.down.get(r) {
                self.down.set(r, cost);
            }
        }
    }

    /// A new leg: the finish is reached from each `(junction, cost)` seed.
    pub fn prepare(&mut self, p: &Potentials, seeds: &[(u32, f32)]) {
        let h = &*p.topology;
        self.start(h);
        self.mark_down(h, seeds);
        // Up the tree in rank order: each ancestor's way down passes its
        // lower neighbours, all of them done by then.
        self.touched.sort_unstable();
        self.ancestors = self.touched.len();
        for &x in &self.touched {
            let b = self.down.get(x);
            if b != INF {
                relax_by(&mut self.down, h, &p.down, x, b);
            }
        }
        self.cutoff = INF;
        self.limit = NONE;
    }

    /// `prepare`, bounded: the start is the junctions `from`, each at no cost;
    /// every potential of `mu * scale + extra` or more reads as that, where
    /// `mu` is the cheapest way from the start to the finish the two searches up
    /// the tree find (INF, unbounded, where there's none). `scale` is 1 or more
    /// and `extra` nothing or more.
    pub fn prepare_bounded(&mut self, p: &Potentials, from: &[u32], seeds: &[(u32, f32)], scale: f32, extra: f32) {
        debug_assert!(scale >= 1.0 && extra >= 0.0);
        let h = &*p.topology;
        self.start(h);
        self.mark_down(h, seeds);
        for &v in from {
            let r = h.rank[v as usize];
            let mut x = r;
            while x != NONE && self.up.get(x).is_nan() {
                self.up.set(x, INF);
                if self.down.get(x).is_nan() {
                    self.touched.push(x);
                }
                x = h.parent[x as usize];
            }
            self.up.set(r, 0.0);
        }
        self.touched.sort_unstable();
        self.ancestors = self.touched.len();
        // Both searches up the tree together, in rank order. Where they
        // meet, `mu` is a way from the start to the finish; `t` falls with
        // it, and a way down already carried on under an earlier `t` only
        // finds more. A way up `mu` or more can't meet one cheaper, nor a
        // way down `t` or more lead to one under `t` (no weight is less than
        // nothing).
        let (mut mu, mut t) = (INF, INF);
        for &x in &self.touched {
            let (u, b) = (self.up.get(x), self.down.get(x));
            // NaN (not an ancestor of both) never compares less.
            if u + b < mu {
                mu = u + b;
                t = mu * scale + extra;
            }
            if b < t {
                relax_by(&mut self.down, h, &p.down, x, b);
            }
            if u < mu {
                relax_by(&mut self.up, h, &p.up, x, u);
            }
        }
        self.cutoff = t;
        // Above the highest way down under `t`, every potential is `t`: a
        // junction's ancestors rank above it.
        self.limit = self.touched.iter().rev().find(|&&x| self.down.get(x) < t).map_or(0, |&x| x + 1);
    }

    /// `prepare`, bounded to an explicit `cutoff`: every potential of `cutoff`
    /// or more reads as `cutoff`; every potential under `cutoff` is exact.
    pub fn prepare_bounded_to(&mut self, p: &Potentials, seeds: &[(u32, f32)], cutoff: f32) {
        self.prepare_cutoff::<false>(p, seeds, cutoff);
    }

    /// Reverse of `prepare_bounded_to`: seeds are `(junction, cost)` reachable
    /// *from* the start, so `get_reverse(p, v)` returns a lower bound on the
    /// cheapest way *from* the start *to* `v`, capped at `cutoff`.
    pub fn prepare_reverse_bounded_to(&mut self, p: &Potentials, seeds: &[(u32, f32)], cutoff: f32) {
        self.prepare_cutoff::<true>(p, seeds, cutoff);
    }

    fn prepare_cutoff<const REV: bool>(&mut self, p: &Potentials, seeds: &[(u32, f32)], cutoff: f32) {
        let h = &*p.topology;
        self.start(h);
        self.mark_down(h, seeds);
        self.touched.sort_unstable();
        self.ancestors = self.touched.len();
        // Forward relaxes downward toward the finish (`p.down`); reverse relaxes
        // upward from the start (`p.up`, which is downward in the transposed graph).
        let relax_w = if REV { &p.up } else { &p.down };
        for &x in &self.touched {
            let b = self.down.get(x);
            if b < cutoff {
                relax_by(&mut self.down, h, relax_w, x, b);
            }
        }
        self.cutoff = cutoff;
        self.limit = self.touched.iter().rev().find(|&&x| self.down.get(x) < cutoff).map_or(0, |&x| x + 1);
    }

    /// What every potential at or above it reads as: INF unless bounded.
    pub fn cutoff(&self) -> f32 {
        self.cutoff
    }

    /// The least a way on from junction `v` to the finish costs, turns left
    /// out: INF where there is none (under `prepare_bounded`, the least of
    /// that and the cutoff).
    pub fn get(&mut self, p: &Potentials, v: u32) -> f32 {
        self.get_dir::<false>(p, v)
    }

    /// Reverse of `get`, paired with `prepare_reverse_bounded_to`: the least a
    /// way from the start to junction `v` costs (capped at `cutoff`).
    pub fn get_reverse(&mut self, p: &Potentials, v: u32) -> f32 {
        self.get_dir::<true>(p, v)
    }

    fn get_dir<const REV: bool>(&mut self, p: &Potentials, v: u32) -> f32 {
        let h = &*p.topology;
        let r = h.rank[v as usize];
        if r >= self.limit {
            return self.cutoff;
        }
        let known = self.pot.get(r);
        if !known.is_nan() {
            return known;
        }
        let mut chain = std::mem::take(&mut self.chain);
        chain.clear();
        // `NONE` is never under `limit`.
        let mut x = r;
        while x < self.limit && self.pot.get(x).is_nan() {
            chain.push(x);
            x = h.parent[x as usize];
        }
        self.evaluated += chain.len();
        // Forward climbs upward along `p.up`; reverse descends from ancestors along `p.down`.
        let fill_w = if REV { &p.down } else { &p.up };
        match fill_w {
            ArcWeights::U16(w) => fill(&mut self.pot, &self.down, h, w, &mut chain, self.cutoff, self.limit),
            ArcWeights::F32(w) => fill(&mut self.pot, &self.down, h, w, &mut chain, self.cutoff, self.limit),
            ArcWeights::Mix2([w0, w1], c) => fill_mix2(&mut self.pot, &self.down, h, ([w0, w1], *c), &mut chain, self.cutoff, self.limit),
        }
        self.chain = chain;
        self.pot.get(r)
    }

    /// Bytes of scratch held.
    pub fn bytes(&self) -> usize {
        self.down.bytes() + self.up.bytes() + self.pot.bytes() + (self.chain.capacity() + self.touched.capacity()) * 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{Metric, Params};
    use crate::graph::Graph;
    use crate::hierarchy::customize::{Encoding, direction_weights};
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order};
    use crate::kinds::{BUSY, RoadClass};
    use crate::test_support::Network;
    use std::sync::Arc;

    struct Random(u32);
    impl Random {
        fn next(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 % n
        }
    }

    /// A jittered grid with streets missing, a few diagonals and busy
    /// roads, and an island of its own off to one side.
    fn town(seed: u32, side: u32) -> Graph {
        let mut rng = Random(seed);
        let mut nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| {
                let (x, y) = ((i % side) as i32, (i / side) as i32);
                [-900_000_000 + x * 4000 + rng.next(900) as i32, 380_000_000 + y * 3000 + rng.next(900) as i32]
            })
            .collect();
        let island = nodes.len() as u32;
        nodes.extend([[-890_000_000, 390_000_000], [-890_000_000, 390_004_000], [-889_996_000, 390_000_000]]);
        let mut n = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = y * side + x;
                let mut link = |b: u32, rng: &mut Random| {
                    if rng.next(10) == 0 {
                        return;
                    }
                    let s = n.edge(a, b);
                    if rng.next(6) == 0 {
                        s.way.road_class = RoadClass::Primary as u8;
                        s.way.level = BUSY;
                    }
                };
                if x + 1 < side {
                    link(a + 1, &mut rng);
                }
                if y + 1 < side {
                    link(a + side, &mut rng);
                }
                if x + 1 < side && y + 1 < side && rng.next(5) == 0 {
                    link(a + side + 1, &mut rng);
                }
            }
        }
        n.edge(island, island + 1);
        n.edge(island + 1, island + 2);
        n.build()
    }

    /// Bounded by any cutoff, from any start, every potential is exactly
    /// the least of the cutoff and the whole one (so never more than it):
    /// asked in any order, with the cutoff over, under or among the costs
    /// of the ways on, and the same scratch reused leg after leg, bounded
    /// or not, against a scratch only ever prepared in full.
    #[test]
    fn a_bounded_potential_is_the_whole_one_cut_off() {
        let mut cut = 0;
        for seed in 1..=4u32 {
            let g = town(seed * 7919, 9 + seed * 2);
            let j = Junctions::of(&g);
            let order = junction_order(
                &j,
                &OrderParams {
                    leaf: 4,
                    ..OrderParams::default()
                },
            );
            let topology = Arc::new(junction_hierarchy(&j, &order).unwrap());
            let mut rng = Random(seed * 31 + 7);
            let (mut whole, mut bounded) = (Query::default(), Query::default());
            let n = g.n_nodes() as u32;
            for model in ["safer", "walk-direct"] {
                let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
                let w = direction_weights(&m, !m.sided());
                for encoding in [Encoding::F32, Encoding::U16] {
                    let p = Potentials::customize(topology.clone(), &j, &w, encoding);
                    for leg in 0..40 {
                        let seeds = [(rng.next(n), rng.next(300) as f32 * 0.37), (rng.next(n), rng.next(300) as f32 * 0.37)];
                        let from = [rng.next(n), rng.next(n)];
                        let (scale, extra) = [(1.0, 0.0), (1.0, 50.0), (1.5, 0.0), (2.0, 600.0), (1.0, 1e9)][leg % 5];
                        whole.prepare(&p, &seeds);
                        if leg % 7 == 6 {
                            // Unbounded on the scratch that's been bounded.
                            bounded.prepare(&p, &seeds);
                            assert_eq!(bounded.cutoff(), INF);
                        } else {
                            bounded.prepare_bounded(&p, &from, &seeds, scale, extra);
                        }
                        let t = bounded.cutoff();
                        // The cutoff is no less than the start's potential.
                        let start = whole.get(&p, from[0]).min(whole.get(&p, from[1]));
                        assert!(t >= start, "seed {seed}, leg {leg}: cutoff {t} under the start's {start}");
                        assert_eq!(t.is_finite(), start.is_finite() && leg % 7 != 6, "seed {seed}, leg {leg}");
                        let k = rng.next(n);
                        for i in 0..n {
                            let v = (i * 7919 + k) % n;
                            let (got, want) = (bounded.get(&p, v), whole.get(&p, v));
                            let context = format!("seed {seed}, {model}, {encoding:?}, leg {leg}, junction {v}");
                            assert!(got <= want, "{context}: {got} over {want}");
                            assert_eq!(got.to_bits(), want.min(t).to_bits(), "{context}: {got}, not {want} cut off at {t}");
                            cut += usize::from(want > t);
                        }
                        assert!(bounded.evaluated <= whole.evaluated, "seed {seed}, leg {leg}");
                    }
                }
            }
        }
        assert!(cut > 1000, "only {cut} potentials over their cutoffs");
    }

    #[test]
    fn reverse_potential_matches_directed_dijkstra_and_cutoff() {
        let g = town(1337, 10);
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let topology = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let mut rng = Random(4242);
        let n = g.n_nodes() as u32;
        for model in ["safer", "walk-direct"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            let w = direction_weights(&m, !m.sided());
            for encoding in [Encoding::F32, Encoding::U16] {
                let p = Potentials::customize(topology.clone(), &j, &w, encoding);
                let mut rev_q = Query::default();
                let mut rev_cut = Query::default();
                let mut fwd_q = Query::default();
                for _ in 0..8 {
                    let s0 = rng.next(n);
                    let s1 = rng.next(n);
                    let c0 = rng.next(200) as f32 * 0.25;
                    let c1 = rng.next(200) as f32 * 0.25;
                    let seeds = [(s0, c0), (s1, c1)];
                    let cutoff = 120.0f32;
                    rev_q.prepare_reverse_bounded_to(&p, &seeds, INF);
                    rev_cut.prepare_reverse_bounded_to(&p, &seeds, cutoff);
                    // Verify reverse potential against single-pair forward potential from each seed.
                    for v in 0..n {
                        let got = rev_q.get_reverse(&p, v);
                        let got_cut = rev_cut.get_reverse(&p, v);
                        assert_eq!(got_cut.to_bits(), got.min(cutoff).to_bits(), "{model} {encoding:?} node {v}");
                        // Run exact Dijkstra from seeds to v over `w` as an independent reference.
                        let mut dist = vec![INF; n as usize];
                        let mut heap = std::collections::BinaryHeap::<std::cmp::Reverse<(u32, u32)>>::new();
                        for &(s, c) in &seeds {
                            if c < dist[s as usize] {
                                dist[s as usize] = c;
                                heap.push(std::cmp::Reverse((c.to_bits(), s)));
                            }
                        }
                        while let Some(std::cmp::Reverse((bits, u))) = heap.pop() {
                            let du = f32::from_bits(bits);
                            if du > dist[u as usize] {
                                continue;
                            }
                            if u == v {
                                break;
                            }
                            for &de in g.out_arcs(u) {
                                let ew = w[de as usize];
                                if ew.is_finite() {
                                    let nd = du + ew;
                                    let nb = g.head(de) as usize;
                                    if nd < dist[nb] {
                                        dist[nb] = nd;
                                        heap.push(std::cmp::Reverse((nd.to_bits(), nb as u32)));
                                    }
                                }
                            }
                        }
                        let exact = dist[v as usize];
                        if exact.is_finite() {
                            assert!(got <= exact * 1.0001 + 1e-4, "{model} {encoding:?} node {v}: rev {got} > exact {exact}");
                            if matches!(encoding, Encoding::F32) {
                                assert!(got >= exact * 0.9999 - 1e-3, "{model} {encoding:?} node {v}: rev {got} < exact {exact}");
                            }
                        } else {
                            assert!(!got.is_finite(), "{model} {encoding:?} node {v}: unreachable got {got}");
                        }
                    }
                    // Verify alternating prepare/get on the same scratch works cleanly.
                    fwd_q.prepare_bounded_to(&p, &seeds, cutoff);
                    assert_eq!(fwd_q.cutoff(), cutoff);
                }
            }
        }
    }

    #[test]
    fn mix2_potentials_match_bounded_and_reverse_queries() {
        let g = town(9001, 10);
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let topology = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let p_lo = Params::builtin("safer", None).unwrap();
        let p_hi = Params {
            distance_influence: 1600.0,
            ..p_lo.clone()
        };
        let p_mid = Params {
            distance_influence: 800.0,
            ..p_lo.clone()
        };
        let w_lo = direction_weights(&Metric::lazy(&g, p_lo), true);
        let w_hi = direction_weights(&Metric::lazy(&g, p_hi), true);
        let w_mid = direction_weights(&Metric::lazy(&g, p_mid), true);
        let pot_lo = Potentials::customize(topology.clone(), &j, &w_lo, Encoding::U16);
        let pot_hi = Potentials::customize(topology.clone(), &j, &w_hi, Encoding::U16);
        let pot_exact = Potentials::customize(topology.clone(), &j, &w_mid, Encoding::F32);
        let (ArcWeights::U16(lo_up), ArcWeights::U16(lo_down)) = (&pot_lo.up, &pot_lo.down) else {
            unreachable!()
        };
        let (ArcWeights::U16(hi_up), ArcWeights::U16(hi_down)) = (&pot_hi.up, &pot_hi.down) else {
            unreachable!()
        };
        let c = (800.0f64 - 200.0) / (1600.0 - 200.0);
        let c0 = crate::hierarchy::customize::f32_down((1.0 - c) * (1.0 - 1e-4));
        let c1 = crate::hierarchy::customize::f32_down(c * (1.0 - 1e-4));
        let mix = Potentials {
            topology: topology.clone(),
            up: ArcWeights::Mix2([lo_up.clone(), hi_up.clone()], [c0, c1]),
            down: ArcWeights::Mix2([lo_down.clone(), hi_down.clone()], [c0, c1]),
        };

        let mut rng = Random(7777);
        let n = g.n_nodes() as u32;
        let (mut whole, mut bounded, mut exact_q, mut rev_q, mut rev_cut) =
            (Query::default(), Query::default(), Query::default(), Query::default(), Query::default());
        for _ in 0..10 {
            let seeds = [(rng.next(n), rng.next(200) as f32 * 0.25), (rng.next(n), rng.next(200) as f32 * 0.25)];
            let from = [rng.next(n), rng.next(n)];
            whole.prepare(&mix, &seeds);
            bounded.prepare_bounded(&mix, &from, &seeds, 1.5, 50.0);
            exact_q.prepare(&pot_exact, &seeds);
            rev_q.prepare_reverse_bounded_to(&mix, &seeds, INF);
            rev_cut.prepare_reverse_bounded_to(&mix, &seeds, 100.0);
            let t = bounded.cutoff();
            for v in 0..n {
                let got_whole = whole.get(&mix, v);
                let got_b = bounded.get(&mix, v);
                let want_exact = exact_q.get(&pot_exact, v);
                assert_eq!(got_b.to_bits(), got_whole.min(t).to_bits(), "node {v}: bounded mismatch");
                assert!(got_whole <= want_exact, "node {v}: Mix2 {got_whole} > exact {want_exact}");
                let r = rev_q.get_reverse(&mix, v);
                let rc = rev_cut.get_reverse(&mix, v);
                assert_eq!(rc.to_bits(), r.min(100.0).to_bits(), "node {v}: rev cutoff mismatch");
            }
        }
    }
}
