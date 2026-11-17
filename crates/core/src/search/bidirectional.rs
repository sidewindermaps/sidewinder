//! Bench-only bidirectional ALT over the same expanded turn states.
//!
//! Quantised landmark bounds are admissible but need not be consistent.
//! Use independent bounds and reopening, and stop only when either frontier
//! proves the incumbent. Adding the two frontier keys is not a safe shortcut.

use super::{Found, Item, LOWER_BOUND_SCALE, Search, Snap, max_settled, portion};
use crate::{
    cost::{INF, Metric},
    geo::haversine,
    graph::{Graph, NONE},
};
use std::collections::HashMap;

pub struct Bidirectional {
    forward: Search,
    backward: Search,
    pub gave_up: bool,
}

impl Bidirectional {
    pub fn new(g: &Graph) -> Self {
        Self {
            forward: Search::new(g),
            backward: Search::new(g),
            gave_up: false,
        }
    }

    pub fn bytes(&self) -> usize {
        self.forward.bytes() + self.backward.bytes()
    }

    pub fn route(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, active: usize) -> Option<Found> {
        // This bench-only experiment has no side states. Walking uses the
        // main specialization rather than silently dropping the setting.
        if m.sided() {
            let found = self.forward.route_tight(g, m, src, dst, active);
            self.gave_up = self.forward.gave_up;
            return found;
        }
        if !m.p.foot && g.has_via_bans() {
            self.run::<true>(g, m, src, dst, active)
        } else {
            self.run::<false>(g, m, src, dst, active)
        }
    }

    fn run<const VIA: bool>(&mut self, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, active: usize) -> Option<Found> {
        self.gave_up = false;
        let (f, b) = (&mut self.forward, &mut self.backward);
        for s in [&mut *f, &mut *b] {
            s.state.reset();
            s.heap.clear();
        }
        let (sf, sb, tf, tb) = (src.edge * 2, src.edge * 2 + 1, dst.edge * 2, dst.edge * 2 + 1);
        let lm = m.alt.as_ref().map(|(lm, div)| (lm, *div, lm.active_count(g.tail(sf), g.tail(tf), active)));
        let hf = |v| {
            let straight = haversine(g.coord(v), dst.point) as f32 * m.min_per_m;
            lm.as_ref().map_or(straight, |(l, div, ls)| {
                straight.max(l.bound(v, g.tail(tf), ls).min(l.bound(v, g.tail(tb), ls)) / div)
            }) * LOWER_BOUND_SCALE
        };
        let hb = |v| {
            let straight = haversine(src.point, g.coord(v)) as f32 * m.min_per_m;
            lm.as_ref().map_or(straight, |(l, div, ls)| {
                straight.max(l.bound(g.head(sf), v, ls).min(l.bound(g.head(sb), v, ls)) / div)
            }) * LOWER_BOUND_SCALE
        };
        let mut best = INF;
        let mut direct = None;
        if src.edge == dst.edge {
            for (de, share) in [(sf, dst.frac - src.frac), (sb, src.frac - dst.frac)] {
                if share >= 0.0 && m.usable(de) && portion(m.weight(de), share) < best {
                    best = portion(m.weight(de), share);
                    direct = Some(de);
                }
            }
        }
        for (de, share) in [(sf, 1.0 - src.frac), (sb, src.frac)] {
            if m.usable(de) {
                let d = portion(m.weight(de), share);
                f.state.set(de, (d, NONE));
                f.heap.push(Item {
                    key: d + hf(g.head(de)),
                    d,
                    de,
                });
            }
        }
        let mut finish = HashMap::new();
        for (end, share) in [(tf, dst.frac), (tb, 1.0 - dst.frac)] {
            if !m.usable(end) {
                continue;
            }
            for &out in g.out_arcs(g.tail(end)) {
                for state in g.states::<VIA>(out ^ 1) {
                    if g.next_state::<VIA>(state, end) == NONE {
                        continue;
                    }
                    let physical = g.physical::<VIA>(state);
                    let d = m.turn(physical, end) + portion(m.weight(end), share);
                    if d < b.get(state) {
                        b.state.set(state, (d, NONE));
                        finish.insert(state, end);
                        b.heap.push(Item {
                            key: d + hb(g.head(physical)),
                            d,
                            de: state,
                        });
                    }
                }
            }
        }
        let mut meet = NONE;
        for de in [sf, sb] {
            if f.get(de) + b.get(de) < best {
                best = f.get(de) + b.get(de);
                meet = de;
            }
        }
        let mut settled = 0;
        while let (Some(front), Some(back)) = (f.heap.peek(), b.heap.peek()) {
            if front.key >= best || back.key >= best {
                break;
            }
            let forwards = front.key <= back.key;
            if forwards {
                let Item { d, de, .. } = f.heap.pop().unwrap();
                if d > f.get(de) {
                    continue;
                }
                let physical = g.physical::<VIA>(de);
                m.turns_from(physical, &mut f.turns);
                for (&arc, &turn) in g.out_arcs(g.head(physical)).iter().zip(&f.turns) {
                    let next = g.next_state::<VIA>(de, arc);
                    if next == NONE {
                        continue;
                    }
                    let nd = d + turn + m.weight(arc);
                    if nd < f.get(next) {
                        f.state.set(next, (nd, de));
                        f.heap.push(Item {
                            key: nd + hf(g.head(arc)),
                            d: nd,
                            de: next,
                        });
                        if nd + b.get(next) < best {
                            best = nd + b.get(next);
                            meet = next;
                        }
                    }
                }
            } else {
                let Item { d, de, .. } = b.heap.pop().unwrap();
                if d > b.get(de) {
                    continue;
                }
                let physical = g.physical::<VIA>(de);
                for prev in g.predecessors::<VIA>(de) {
                    let p = g.physical::<VIA>(prev);
                    let nd = d + m.turn(p, physical) + m.weight(physical);
                    if nd < b.get(prev) {
                        b.state.set(prev, (nd, de));
                        b.heap.push(Item {
                            key: nd + hb(g.head(p)),
                            d: nd,
                            de: prev,
                        });
                        if nd + f.get(prev) < best {
                            best = nd + f.get(prev);
                            meet = prev;
                        }
                    }
                }
            }
            settled += 1;
            if settled > max_settled() {
                self.gave_up = true;
                return None;
            }
        }
        if meet == NONE {
            return direct.map(|de| Found {
                sides: Vec::new(),
                weight: best,
                des: vec![de],
                same_edge: true,
                settled,
            });
        }
        let mut des = Vec::new();
        let mut cur = meet;
        while cur != NONE {
            des.push(g.physical::<VIA>(cur));
            cur = f.state.get(cur).1;
        }
        des.reverse();
        cur = meet;
        while b.state.get(cur).1 != NONE {
            cur = b.state.get(cur).1;
            des.push(g.physical::<VIA>(cur));
        }
        des.push(finish[&cur]);
        // Add in travel order, like the ordinary search. The backward half's
        // floating-point additions have a different rounding order.
        let mut weight = portion(m.weight(des[0]), if des[0] == sf { 1.0 - src.frac } else { src.frac });
        for (i, pair) in des.windows(2).enumerate() {
            let share = if i + 2 == des.len() {
                if pair[1] == tf { dst.frac } else { 1.0 - dst.frac }
            } else {
                1.0
            };
            weight = weight + m.turn(pair[0], pair[1]) + portion(m.weight(pair[1]), share);
        }
        Some(Found {
            sides: Vec::new(),
            weight,
            des,
            same_edge: false,
            settled,
        })
    }
}
