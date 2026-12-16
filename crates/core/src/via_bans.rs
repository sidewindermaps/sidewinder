//! Extra search directions for the prefixes of banned bike sequences.
//! They share the original stretch's geometry and price. Ordinary directions
//! stay unchanged; only turns at marked junctions need the sparse table.
use crate::graph::{Graph, NONE};
use crate::kinds::{N_CAR_BAN, N_VIA_BAN};

impl Graph {
    #[inline]
    pub fn physical<const VIA: bool>(&self, state: u32) -> u32 {
        if VIA && state as usize >= self.n_edges() * 2 {
            self.via_states[state as usize - self.n_edges() * 2]
        } else {
            state
        }
    }

    #[inline]
    pub fn next_state<const VIA: bool>(&self, state: u32, next: u32) -> u32 {
        if !VIA {
            return next;
        }
        let turns = self.via_turns_at(state, self.head(self.physical::<VIA>(state)));
        turns.binary_search_by_key(&next, |r| r[1]).map_or(next, |i| turns[i][2])
    }

    #[inline]
    pub fn via_turns_at(&self, state: u32, node: u32) -> &[[u32; 3]] {
        if self.node_flags[node as usize] & u32::from(N_VIA_BAN) == 0 {
            return &[];
        }
        let first = self.via_turns.partition_point(|r| r[0] < state);
        let end = first + self.via_turns[first..].partition_point(|r| r[0] == state);
        &self.via_turns[first..end]
    }

    #[inline]
    pub fn states<const VIA: bool>(&self, de: u32) -> impl Iterator<Item = u32> + '_ {
        self.via_tables(false).states::<VIA>(de)
    }

    /// Incoming states in the expanded graph, for the backward detour tree.
    #[inline]
    pub fn predecessors<const VIA: bool>(&self, state: u32) -> impl Iterator<Item = u32> + '_ {
        self.via_tables(false).predecessors::<VIA>(state)
    }

    pub fn has_via_bans(&self) -> bool {
        !self.via_turns.is_empty()
    }

    /// The via-way states a point search reads: the bike's (as the methods
    /// above), or the car's own (`car_via_*`, marked by `N_CAR_BAN`).
    #[inline]
    pub fn via_tables(&self, car: bool) -> ViaTables<'_> {
        if car {
            ViaTables {
                g: self,
                states: self.car_via_states,
                turns: self.car_via_turns,
                back: self.car_via_back,
                clones: self.car_via_clones,
                flag: u32::from(N_CAR_BAN),
            }
        } else {
            ViaTables {
                g: self,
                states: self.via_states,
                turns: self.via_turns,
                back: self.via_back,
                clones: self.via_clones,
                flag: u32::from(N_VIA_BAN),
            }
        }
    }
}

/// One traveller's via-way automaton over a graph: `Graph::physical`,
/// `next_state`, `via_turns_at`, `states` and `predecessors`, over the bike's
/// tables or the car's.
#[derive(Clone, Copy)]
pub struct ViaTables<'g> {
    g: &'g Graph,
    states: &'g [u32],
    turns: &'g [[u32; 3]],
    back: &'g [[u32; 2]],
    clones: &'g [[u32; 2]],
    flag: u32,
}

impl<'g> ViaTables<'g> {
    /// Directions and extra states together: what a search's state holds.
    pub fn len(&self) -> usize {
        self.g.n_edges() * 2 + self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn physical<const VIA: bool>(&self, state: u32) -> u32 {
        if VIA && state as usize >= self.g.n_edges() * 2 {
            self.states[state as usize - self.g.n_edges() * 2]
        } else {
            state
        }
    }

    #[inline]
    pub fn next_state<const VIA: bool>(&self, state: u32, next: u32) -> u32 {
        if !VIA {
            return next;
        }
        let turns = self.turns_at(state, self.g.head(self.physical::<VIA>(state)));
        turns.binary_search_by_key(&next, |r| r[1]).map_or(next, |i| turns[i][2])
    }

    #[inline]
    pub fn turns_at(&self, state: u32, node: u32) -> &[[u32; 3]] {
        if self.g.node_flags[node as usize] & self.flag == 0 {
            return &[];
        }
        let first = self.turns.partition_point(|r| r[0] < state);
        let end = first + self.turns[first..].partition_point(|r| r[0] == state);
        &self.turns[first..end]
    }

    /// All expanded search states for direction `de` under this traveller's via-way table.
    #[inline]
    pub fn states<const VIA: bool>(self, de: u32) -> impl Iterator<Item = u32> + 'g {
        let extra = if VIA && self.g.node_flags[self.g.head(de) as usize] & self.flag != 0 {
            let first = self.clones.partition_point(|r| r[0] < de);
            &self.clones[first..]
        } else {
            &[]
        };
        std::iter::once(de).chain(extra.iter().take_while(move |r| r[0] == de).map(|r| r[1]))
    }

    /// Incoming states in the expanded graph, for backward searches.
    #[inline]
    pub fn predecessors<const VIA: bool>(self, state: u32) -> impl Iterator<Item = u32> + 'g {
        let this = self;
        let de = this.physical::<VIA>(state);
        let ordinary = this
            .g
            .out_arcs(this.g.tail(de))
            .iter()
            .map(|&a| a ^ 1)
            .filter(move |&a| this.next_state::<VIA>(a, de) == state);
        let extra = if VIA {
            let first = this.back.partition_point(|r| r[0] < state);
            &this.back[first..]
        } else {
            &[]
        };
        ordinary.chain(extra.iter().take_while(move |r| r[0] == state).map(|r| r[1]))
    }
}

/// Compiled at build time, stored as optional flat graph sections.
#[derive(Default)]
pub struct Expanded {
    pub states: Vec<u32>,
    pub turns: Vec<[u32; 3]>,
    pub back: Vec<[u32; 2]>,
    pub clones: Vec<[u32; 2]>,
    pub junctions: Vec<u32>,
}

#[derive(Default)]
struct Prefix {
    next: std::collections::BTreeMap<u32, usize>,
    fail: usize,
    banned: bool,
    last: u32,
    depth: usize,
}

/// A prefix trie with suffix links keeps overlapping restrictions together.
/// `bans` includes the forbidden alternatives along an only_* sequence.
pub fn expand(bans: &[Vec<u32>], directions: usize, head: impl Fn(u32) -> u32, outgoing: impl Fn(u32) -> Vec<u32>) -> Expanded {
    let mut trie = vec![Prefix::default()];
    for path in bans {
        let mut at = 0;
        for &de in path {
            let next = if let Some(&n) = trie[at].next.get(&de) {
                n
            } else {
                let n = trie.len();
                trie.push(Prefix {
                    last: de,
                    depth: trie[at].depth + 1,
                    ..Default::default()
                });
                trie[at].next.insert(de, n);
                n
            };
            at = next;
        }
        trie[at].banned = true;
    }
    let step = |trie: &[Prefix], mut at: usize, de| {
        while at != 0 && !trie[at].next.contains_key(&de) {
            at = trie[at].fail;
        }
        trie[at].next.get(&de).copied().unwrap_or(0)
    };
    let mut queue: std::collections::VecDeque<usize> = trie[0].next.values().copied().collect();
    while let Some(at) = queue.pop_front() {
        for (de, n) in trie[at].next.clone() {
            trie[n].fail = step(&trie, trie[at].fail, de);
            trie[n].banned |= trie[trie[n].fail].banned;
            queue.push_back(n);
        }
    }
    let mut out = Expanded::default();
    let mut ids = vec![NONE; trie.len()];
    for (i, p) in trie.iter().enumerate().skip(1).filter(|(_, p)| !p.banned) {
        ids[i] = if p.depth == 1 {
            p.last
        } else {
            let id = directions as u32 + out.states.len() as u32;
            out.states.push(p.last);
            out.clones.push([p.last, id]);
            id
        };
    }
    for (i, p) in trie.iter().enumerate().skip(1).filter(|(_, p)| !p.banned) {
        let state = ids[i];
        out.junctions.push(head(p.last));
        for de in outgoing(p.last) {
            let next = step(&trie, i, de);
            let to = if trie[next].banned {
                NONE
            } else if trie[next].depth > 1 {
                ids[next]
            } else {
                de
            };
            if to != de || p.depth > 1 {
                out.turns.push([state, de, to]);
            }
            // Ordinary incoming states are enumerated from the street graph.
            if to != NONE && p.depth > 1 {
                out.back.push([to, state]);
            }
        }
    }
    out.turns.sort_unstable();
    out.back.sort_unstable();
    out.clones.sort_unstable();
    out.junctions.sort_unstable();
    out.junctions.dedup();
    out
}

#[cfg(test)]
mod tests {
    use crate::test_support::Network;

    #[test]
    fn via_tables_iterates_bike_and_car_states_and_predecessors() {
        let mut net = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [1500, 1000]]);
        for (a, b) in [(0, 1), (1, 2), (2, 3), (1, 4), (4, 2)] {
            net.edge(a, b);
        }
        let mut g = net.build();
        let bike_ex = super::expand(&[vec![0, 2, 4]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let car_ex = super::expand(&[vec![0, 6, 8]], g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let mut flags = g.node_flags.to_vec();
        for v in bike_ex.junctions {
            flags[v as usize] |= u32::from(crate::kinds::N_VIA_BAN);
        }
        for v in car_ex.junctions {
            flags[v as usize] |= u32::from(crate::kinds::N_CAR_BAN);
        }
        g.node_flags = flags.leak();
        g.via_states = bike_ex.states.leak();
        g.via_turns = bike_ex.turns.leak();
        g.via_back = bike_ex.back.leak();
        g.via_clones = bike_ex.clones.leak();
        g.car_via_states = car_ex.states.leak();
        g.car_via_turns = car_ex.turns.leak();
        g.car_via_back = car_ex.back.leak();
        g.car_via_clones = car_ex.clones.leak();

        let bike = g.via_tables(false);
        let car = g.via_tables(true);
        let bike_d2: Vec<u32> = bike.states::<true>(2).collect();
        assert_eq!(bike_d2, g.states::<true>(2).collect::<Vec<_>>());
        assert_eq!(bike_d2.len(), 2);
        assert_eq!(car.states::<true>(2).collect::<Vec<_>>(), vec![2]);
        assert_eq!(car.states::<true>(6).collect::<Vec<_>>().len(), 2);
        assert_eq!(car.states::<false>(6).collect::<Vec<_>>(), vec![6]);

        let bike_clone = bike_d2[1];
        assert_eq!(
            bike.predecessors::<true>(bike_clone).collect::<Vec<_>>(),
            g.predecessors::<true>(bike_clone).collect::<Vec<_>>()
        );
        assert_eq!(bike.predecessors::<true>(4).collect::<Vec<_>>(), g.predecessors::<true>(4).collect::<Vec<_>>());
        assert!(!bike.predecessors::<true>(4).any(|p| p == bike_clone));
        let car_clone = car.states::<true>(6).nth(1).unwrap();
        assert!(!car.predecessors::<true>(8).any(|p| p == car_clone));
        assert_eq!(car.predecessors::<true>(car_clone).collect::<Vec<_>>(), vec![0]);
        assert!(car.predecessors::<false>(4).any(|p| p == 2));
    }
}
