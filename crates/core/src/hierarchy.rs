//! The contraction hierarchy for long trips: built once per map, shared across
//! every mode and profile.
//!
//! Its states are the search's: each direction of every stretch, then the
//! bike's via-way clones, then the car's. Its transitions are the union of
//! every mode's legal moves at a junction. Walking ignores bans and one-ways,
//! so every arrival at a junction may leave by any of its stretches, U-turns
//! included; the bike's and the car's via tables add their clones. Nothing
//! here knows a price: a mode that may not take a transition gives it an
//! infinite weight when a metric is customized (milestone 2), so a profile,
//! its preferences, the modifiers, or a mode made later, customize the same
//! hierarchy. Only a new kind of *state* (a third via table, walking sides)
//! would need a new one.
//!
//! The order (`order`) is nested dissection of the junction graph by
//! inertial flow, lifted to states. Contracting the states in that order
//! joins each one's higher neighbours; those fill arcs, with the original
//! transitions, are the hierarchy (its chordal completion). Each state's
//! lowest higher neighbour is its parent in the elimination tree.
//!
//! Hierarchy ids are ranks: id `h` is the `h`-th state contracted.
//!
//! Measured across regional graphs: ~9.5 arcs/state on Missouri and ~10.9 on California, over
//! the design's gate of 8. Milestone 1b took the node-based hierarchy
//! instead (`junction_hierarchy`: junctions, no turns, one arc a stretch
//! either way), customized per profile (`customize`) and used as the
//! search's estimate (`search::potential`). Milestone 2 builds it alone:
//! the junctions ordered without any state (`junction_order`), the `.hier`
//! file over junctions, customization in parallel, and each profile's
//! weights as u16 in a file of their own (`weights`). Milestone 3 serves
//! them: a map loads its `.hier` and weights (`pool`), and a request whose
//! profile has weights gets them as the search's estimate. The
//! turn-expanded union, its order and completion stay as milestone 1's
//! measurement (`sidewinder hierarchy --expanded`).

use crate::graph::{Graph, GraphLayout, HotEdge, NONE};
use crate::kinds::{N_CAR_BAN, N_VIA_BAN};
use crate::sections::{MappedSections, MappedSlice};
use anyhow::{Context, Result, bail, ensure};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub mod customize;
pub mod distance;
mod order;
pub mod pool;
pub mod reuse;
pub mod rphast;
pub mod turn_table;
pub mod weights;
pub use customize::{Estimate, Potentials};
pub use order::{Lift, OrderParams, junction_order, order};
pub use pool::Pool;
pub use rphast::{NodeRphastQuery, NodeTargetSelection};
pub use turn_table::TurnTable;

/// The `.hier` file: `graph_id`, rank, the upward arcs, optional downward
/// arcs (`down_first`, `down_head`, `down_arc`), the elimination tree and a
/// meta JSON, as named sections (`sections.rs`).
pub const MAGIC: &[u8; 8] = b"SWHIER04";
/// Bump when a section changes shape or meaning; a reader refuses another
/// format.
pub const FORMAT: u32 = 4;

/// The file beside a graph that holds its hierarchy.
pub fn path_for(graph: &Path) -> PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".hier");
    PathBuf::from(p)
}

/// Zero-copy stretch endpoint view for `Junctions`.
#[derive(Clone, Copy)]
pub enum JunctionEdges<'a> {
    V4 { from: &'a [u32], to: &'a [u32] },
    V5(&'a [HotEdge]),
}

/// The junction graph: what the order cuts and the node-based hierarchy is
/// made of. Each stretch joins its two junctions; `arc_de` lists the
/// directions leaving each junction, as `Graph::out_arcs`.
#[derive(Clone, Copy)]
pub struct Junctions<'a> {
    pub coord: &'a [[i32; 2]],
    pub first_out: &'a [u32],
    pub arc_de: &'a [u32],
    pub edges: JunctionEdges<'a>,
}

impl<'a> Junctions<'a> {
    pub fn of(g: &'a Graph) -> Junctions<'a> {
        let edges = match g.layout {
            GraphLayout::V4 { edge_from, edge_to, .. } => JunctionEdges::V4 { from: edge_from, to: edge_to },
            GraphLayout::V5 { edges_hot, .. } => JunctionEdges::V5(edges_hot),
        };
        Junctions {
            coord: g.node_coord,
            first_out: g.first_out,
            arc_de: g.arc_de,
            edges,
        }
    }
    pub fn n_junctions(&self) -> usize {
        self.coord.len()
    }
    pub fn n_stretches(&self) -> usize {
        match self.edges {
            JunctionEdges::V4 { from, .. } => from.len(),
            JunctionEdges::V5(hot) => hot.len(),
        }
    }
    #[inline(always)]
    pub fn edge_from(&self, e: usize) -> u32 {
        match self.edges {
            JunctionEdges::V4 { from, .. } => from[e],
            JunctionEdges::V5(hot) => hot[e].from,
        }
    }
    #[inline(always)]
    pub fn edge_to(&self, e: usize) -> u32 {
        match self.edges {
            JunctionEdges::V4 { to, .. } => to[e],
            JunctionEdges::V5(hot) => hot[e].to,
        }
    }
    pub fn out_arcs(&self, v: u32) -> &'a [u32] {
        &self.arc_de[self.first_out[v as usize] as usize..self.first_out[v as usize + 1] as usize]
    }
    #[inline(always)]
    pub fn head(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        match self.edges {
            JunctionEdges::V4 { from, to } => {
                if de & 1 == 0 {
                    to[e]
                } else {
                    from[e]
                }
            }
            JunctionEdges::V5(hot) => {
                let h = hot[e];
                if de & 1 == 0 { h.to } else { h.from }
            }
        }
    }
}

/// The union expanded graph: the junction graph the order is made on, and
/// every state with every transition any mode may take.
pub struct Union {
    pub coord: Cow<'static, [[i32; 2]]>,
    pub first_out: Cow<'static, [u32]>,
    /// Directions leaving each junction, as `Graph::out_arcs`.
    pub arc_de: Cow<'static, [u32]>,
    pub edge_from: Cow<'static, [u32]>,
    pub edge_to: Cow<'static, [u32]>,
    /// Each extra state's direction, the bike's clones first, then the car's.
    pub clone_of: Vec<u32>,
    /// How many of `clone_of` are the bike's.
    pub bike_clones: usize,
    /// Junctions where the bike's or the car's via tables act, ascending.
    pub via_junctions: Vec<u32>,
    /// The extra states by their direction, (direction, state), sorted.
    clones: Vec<[u32; 2]>,
    /// Transitions by state, each list sorted: `succ[first_succ[x]..first_succ[x + 1]]`.
    first_succ: Vec<u32>,
    succ: Vec<u32>,
}

impl Union {
    /// The graph's union of bike, foot and car states and transitions.
    pub fn from_graph(g: &Graph) -> Result<Union> {
        let dirs = g.n_edges() * 2;
        let (nb, nc) = (g.via_states.len(), g.car_via_states.len());
        let n = dirs + nb + nc;
        ensure!(n < NONE as usize, "{n} states don't fit a u32");
        // The car's own ids for its clones start at `dirs`, as the bike's do;
        // in the union they follow the bike's.
        let car = |y: u32| if y as usize >= dirs { y + nb as u32 } else { y };
        let mut clone_of = g.via_states.to_vec();
        clone_of.extend_from_slice(g.car_via_states);
        let mut clones: Vec<[u32; 2]> = g.via_clones.to_vec();
        clones.extend(g.car_via_clones.iter().map(|&[d, c]| [d, car(c)]));
        clones.sort_unstable();
        let (bike_t, car_t) = (g.via_tables(false), g.via_tables(true));
        let mut first_succ = Vec::with_capacity(n + 1);
        first_succ.push(0u32);
        let mut succ = Vec::with_capacity(n * 4);
        let mut buf = Vec::new();
        for x in 0..n as u32 {
            buf.clear();
            if (x as usize) < dirs {
                // Any mode without a ban here (walking) takes every arc; the
                // bike's and car's tables may send it to a clone instead.
                let v = g.head(x);
                buf.extend_from_slice(g.out_arcs(v));
                buf.extend(bike_t.turns_at(x, v).iter().filter(|r| r[2] != NONE).map(|r| r[2]));
                buf.extend(car_t.turns_at(x, v).iter().filter(|r| r[2] != NONE).map(|r| car(r[2])));
            } else if (x as usize) < dirs + nb {
                let v = g.head(g.via_states[x as usize - dirs]);
                buf.extend(g.out_arcs(v).iter().map(|&a| bike_t.next_state::<true>(x, a)).filter(|&y| y != NONE));
            } else {
                let own = x - nb as u32;
                let v = g.head(g.car_via_states[own as usize - dirs]);
                buf.extend(g.out_arcs(v).iter().map(|&a| car_t.next_state::<true>(own, a)).filter(|&y| y != NONE).map(car));
            }
            buf.sort_unstable();
            buf.dedup();
            succ.extend_from_slice(&buf);
            first_succ.push(u32::try_from(succ.len()).context("more than 4 G transitions")?);
        }
        let (edge_from, edge_to) = match g.layout {
            GraphLayout::V4 { edge_from, edge_to, .. } => (Cow::Borrowed(edge_from), Cow::Borrowed(edge_to)),
            GraphLayout::V5 { edges_hot, .. } => (
                Cow::Owned(edges_hot.iter().map(|h| h.from).collect()),
                Cow::Owned(edges_hot.iter().map(|h| h.to).collect()),
            ),
        };
        Ok(Union {
            coord: Cow::Borrowed(g.node_coord),
            first_out: Cow::Borrowed(g.first_out),
            arc_de: Cow::Borrowed(g.arc_de),
            edge_from,
            edge_to,
            clone_of,
            bike_clones: nb,
            via_junctions: (0..g.n_nodes() as u32)
                .filter(|&v| g.node_flags[v as usize] & u32::from(N_VIA_BAN | N_CAR_BAN) != 0)
                .collect(),
            clones,
            first_succ,
            succ,
        })
    }

    pub fn n_junctions(&self) -> usize {
        self.coord.len()
    }
    pub fn n_stretches(&self) -> usize {
        self.edge_from.len()
    }
    /// Its junction graph.
    pub fn junctions(&self) -> Junctions<'_> {
        Junctions {
            coord: &self.coord,
            first_out: &self.first_out,
            arc_de: &self.arc_de,
            edges: JunctionEdges::V4 {
                from: &self.edge_from,
                to: &self.edge_to,
            },
        }
    }
    /// Directions: the first states.
    pub fn dirs(&self) -> usize {
        self.edge_from.len() * 2
    }
    pub fn n_states(&self) -> usize {
        self.dirs() + self.clone_of.len()
    }
    /// Directed transitions.
    pub fn n_transitions(&self) -> usize {
        self.succ.len()
    }
    pub fn successors(&self, x: u32) -> &[u32] {
        &self.succ[self.first_succ[x as usize] as usize..self.first_succ[x as usize + 1] as usize]
    }
    pub fn out_arcs(&self, v: u32) -> &[u32] {
        &self.arc_de[self.first_out[v as usize] as usize..self.first_out[v as usize + 1] as usize]
    }
    pub fn head(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        if de & 1 == 0 { self.edge_to[e] } else { self.edge_from[e] }
    }
    /// The direction a state travels: itself, or a clone's direction.
    pub fn physical(&self, x: u32) -> u32 {
        if (x as usize) < self.dirs() {
            x
        } else {
            self.clone_of[x as usize - self.dirs()]
        }
    }
    /// The extra states of a direction.
    pub fn clones_of(&self, de: u32) -> impl Iterator<Item = u32> + '_ {
        let first = self.clones.partition_point(|r| r[0] < de);
        self.clones[first..].iter().take_while(move |r| r[0] == de).map(|r| r[1])
    }
    /// The states arriving at a junction: each direction arriving, in
    /// `out_arcs` order, followed by its clones.
    pub fn arrivals(&self, v: u32, out: &mut Vec<u32>) {
        for &a in self.out_arcs(v) {
            out.push(a ^ 1);
            out.extend(self.clones_of(a ^ 1));
        }
    }
    /// A stretch's states: forward with its clones, then backward with its.
    pub fn stretch_states(&self, s: u32, out: &mut Vec<u32>) {
        for de in [s * 2, s * 2 + 1] {
            out.push(de);
            out.extend(self.clones_of(de));
        }
    }

    /// The union inside a box (west, south, east, north, in the graph's
    /// units): its junctions, the stretches with both ends in it, their
    /// clones and the transitions among them. For measurements on a crop.
    pub fn within(&self, bbox: [i32; 4]) -> Union {
        let inside = |c: [i32; 2]| c[0] >= bbox[0] && c[0] <= bbox[2] && c[1] >= bbox[1] && c[1] <= bbox[3];
        let mut junction = vec![NONE; self.n_junctions()];
        let mut coord = Vec::new();
        for (v, &c) in self.coord.iter().enumerate() {
            if inside(c) {
                junction[v] = coord.len() as u32;
                coord.push(c);
            }
        }
        let mut stretch = vec![NONE; self.n_stretches()];
        let (mut edge_from, mut edge_to) = (Vec::new(), Vec::new());
        for s in 0..self.n_stretches() {
            let (a, b) = (junction[self.edge_from[s] as usize], junction[self.edge_to[s] as usize]);
            if a != NONE && b != NONE {
                stretch[s] = edge_from.len() as u32;
                edge_from.push(a);
                edge_to.push(b);
            }
        }
        let dir = |de: u32| {
            let s = stretch[de as usize / 2];
            if s == NONE { NONE } else { s * 2 + (de & 1) }
        };
        let mut first_out = vec![0u32];
        let mut arc_de = Vec::new();
        for v in 0..self.n_junctions() as u32 {
            if junction[v as usize] != NONE {
                arc_de.extend(self.out_arcs(v).iter().map(|&a| dir(a)).filter(|&d| d != NONE));
                first_out.push(arc_de.len() as u32);
            }
        }
        let new_dirs = edge_from.len() as u32 * 2;
        let mut clone = vec![NONE; self.clone_of.len()];
        let mut clone_of = Vec::new();
        let mut bike_clones = 0;
        for (i, &d) in self.clone_of.iter().enumerate() {
            if dir(d) != NONE {
                clone[i] = new_dirs + clone_of.len() as u32;
                clone_of.push(dir(d));
                bike_clones += usize::from(i < self.bike_clones);
            }
        }
        let state = |x: u32| {
            if (x as usize) < self.dirs() {
                dir(x)
            } else {
                clone[x as usize - self.dirs()]
            }
        };
        let mut clones: Vec<[u32; 2]> = clone_of.iter().enumerate().map(|(i, &d)| [d, new_dirs + i as u32]).collect();
        clones.sort_unstable();
        let mut first_succ = vec![0u32];
        let mut succ = Vec::new();
        for x in 0..self.n_states() as u32 {
            if state(x) != NONE {
                succ.extend(self.successors(x).iter().map(|&y| state(y)).filter(|&y| y != NONE));
                first_succ.push(succ.len() as u32);
            }
        }
        Union {
            coord: Cow::Owned(coord),
            first_out: Cow::Owned(first_out),
            arc_de: Cow::Owned(arc_de),
            edge_from: Cow::Owned(edge_from),
            edge_to: Cow::Owned(edge_to),
            clone_of,
            bike_clones,
            via_junctions: self.via_junctions.iter().map(|&v| junction[v as usize]).filter(|&v| v != NONE).collect(),
            clones,
            first_succ,
            succ,
        }
    }

    /// The same union with every chain of degree-2 junctions collapsed into
    /// one stretch: what long-trips.md 2.9's optional saving would build.
    /// Measured, not taken. A junction stays when it has via bans
    /// (`via_junctions`) or a clone's stretch, or ends a stretch that is a
    /// loop. A U-turn inside a chain has no state left to be in: the
    /// saving's own case.
    pub fn collapsed(&self) -> Result<Union> {
        let (n, dirs) = (self.n_junctions(), self.dirs());
        let mut cloned = vec![false; self.n_stretches()];
        for &d in &self.clone_of {
            cloned[d as usize / 2] = true;
        }
        let ring = |de: u32| self.edge_from[de as usize / 2] == self.edge_to[de as usize / 2];
        let mut kept: Vec<bool> = (0..n as u32)
            .map(|v| {
                let a = self.out_arcs(v);
                !(a.len() == 2
                    && a[0] >> 1 != a[1] >> 1
                    && !ring(a[0])
                    && !ring(a[1])
                    && self.via_junctions.binary_search(&v).is_err()
                    && !cloned[a[0] as usize / 2]
                    && !cloned[a[1] as usize / 2])
            })
            .collect();
        // The other way out of a through junction.
        let onward = |de: u32| {
            let a = self.out_arcs(self.head(de));
            if a[0] == de ^ 1 { a[1] } else { a[0] }
        };
        // A ring of through junctions keeps its lowest stretch's start.
        let mut seen = vec![false; self.n_stretches()];
        for v in 0..n as u32 {
            if kept[v as usize] {
                for &a in self.out_arcs(v) {
                    let mut de = a;
                    while !seen[de as usize / 2] {
                        seen[de as usize / 2] = true;
                        if kept[self.head(de) as usize] {
                            break;
                        }
                        de = onward(de);
                    }
                }
            }
        }
        for s in 0..self.n_stretches() {
            if !seen[s] {
                kept[self.edge_from[s] as usize] = true;
                let mut de = s as u32 * 2;
                while !seen[de as usize / 2] {
                    seen[de as usize / 2] = true;
                    if kept[self.head(de) as usize] {
                        break;
                    }
                    de = onward(de);
                }
            }
        }
        let mut new_id = vec![NONE; n];
        let mut coord = Vec::new();
        for v in 0..n {
            if kept[v] {
                new_id[v] = coord.len() as u32;
                coord.push(self.coord[v]);
            }
        }
        // Chains, each from its first direction: its new direction, and the
        // original direction it ends with.
        let mut new_dir = vec![NONE; dirs];
        let mut last_of = Vec::new();
        let (mut edge_from, mut edge_to) = (Vec::new(), Vec::new());
        let mut done = vec![false; self.n_stretches()];
        for v in 0..n as u32 {
            if !kept[v as usize] {
                continue;
            }
            for &a in self.out_arcs(v) {
                if done[a as usize / 2] {
                    continue;
                }
                let mut de = a;
                loop {
                    done[de as usize / 2] = true;
                    if kept[self.head(de) as usize] {
                        break;
                    }
                    de = onward(de);
                }
                let s = edge_from.len() as u32;
                edge_from.push(new_id[v as usize]);
                edge_to.push(new_id[self.head(de) as usize]);
                new_dir[a as usize] = s * 2;
                new_dir[(de ^ 1) as usize] = s * 2 + 1;
                last_of.extend([de, a ^ 1]);
            }
        }
        let mut first_out = vec![0u32];
        let mut arc_de = Vec::new();
        for v in 0..n as u32 {
            if kept[v as usize] {
                arc_de.extend(self.out_arcs(v).iter().map(|&a| new_dir[a as usize]));
                first_out.push(arc_de.len() as u32);
            }
        }
        ensure!(arc_de.iter().all(|&d| d != NONE), "a junction's arc has no chain");
        let new_dirs = edge_from.len() as u32 * 2;
        let map = |y: u32| {
            if (y as usize) < dirs {
                new_dir[y as usize]
            } else {
                y - dirs as u32 + new_dirs
            }
        };
        let clone_of: Vec<u32> = self.clone_of.iter().map(|&d| new_dir[d as usize]).collect();
        ensure!(clone_of.iter().all(|&d| d != NONE), "a clone's stretch was collapsed");
        let mut clones: Vec<[u32; 2]> = clone_of.iter().enumerate().map(|(i, &d)| [d, new_dirs + i as u32]).collect();
        clones.sort_unstable();
        let mut first_succ = vec![0u32];
        let mut succ = Vec::new();
        let mut buf = Vec::new();
        let from = last_of.iter().copied().chain(dirs as u32..self.n_states() as u32);
        for x in from {
            buf.clear();
            buf.extend(self.successors(x).iter().map(|&y| map(y)));
            ensure!(buf.iter().all(|&y| y != NONE), "a transition into a chain's middle");
            buf.sort_unstable();
            buf.dedup();
            succ.extend_from_slice(&buf);
            first_succ.push(succ.len() as u32);
        }
        Ok(Union {
            coord: Cow::Owned(coord),
            first_out: Cow::Owned(first_out),
            arc_de: Cow::Owned(arc_de),
            edge_from: Cow::Owned(edge_from),
            edge_to: Cow::Owned(edge_to),
            clone_of,
            bike_clones: self.bike_clones,
            via_junctions: self.via_junctions.iter().map(|&v| new_id[v as usize]).collect(),
            clones,
            first_succ,
            succ,
        })
    }
}

/// The hierarchy: every place's rank (a junction's, or milestone 1's
/// state's), the upward arcs of each by rank (heads sorted), and the
/// elimination tree. Built in memory, or read from a mapped `.hier`.
pub struct Hierarchy {
    /// Each place's hierarchy id.
    pub rank: MappedSlice<u32>,
    pub up_first: MappedSlice<u32>,
    pub up_head: MappedSlice<u32>,
    /// Each hierarchy id's parent, its lowest upward neighbour (`NONE` for a root).
    pub parent: MappedSlice<u32>,
    /// Distinct undirected pairs among the original arcs (stretches or
    /// transitions): the arcs that aren't fill. 0 for a hierarchy read back.
    pub original_arcs: usize,
}

/// The downward arcs by their upper end, each list by lower end: what
/// customization reads (`first`, then each arc's lower end in `head` and
/// its index among the upward arcs in `arc`). Queries never read it.
pub struct Down {
    pub first: MappedSlice<u32>,
    pub head: MappedSlice<u32>,
    pub arc: MappedSlice<u32>,
}

impl Down {
    /// The downward arcs into hierarchy id `y`: (lower end, upward arc index).
    pub fn into(&self, y: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        let r = self.first[y as usize] as usize..self.first[y as usize + 1] as usize;
        self.head[r.clone()].iter().copied().zip(self.arc[r].iter().copied())
    }
}

/// FNV-1a over little-endian u32s, eight bytes at a time.
fn fnv(hash: u64, words: &[u32]) -> u64 {
    let mut hash = hash;
    for pair in words.chunks(2) {
        let word = u64::from(pair[0]) | pair.get(1).map_or(0, |&w| u64::from(w) << 32);
        hash = (hash ^ word).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl Hierarchy {
    pub fn n_states(&self) -> usize {
        self.rank.len()
    }
    pub fn n_arcs(&self) -> usize {
        self.up_head.len()
    }
    /// Upward neighbours of hierarchy id `h`.
    pub fn up(&self, h: u32) -> &[u32] {
        &self.up_head[self.up_first[h as usize] as usize..self.up_first[h as usize + 1] as usize]
    }

    /// What identifies this hierarchy: a hash of its ranks and upward arcs,
    /// as 16 hex digits. Weights files carry it; the same graph ordered the
    /// same way gives the same id.
    pub fn id(&self) -> String {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for words in [&self.rank, &self.up_first, &self.up_head] {
            hash = fnv(hash, words);
        }
        format!("{hash:016x}")
    }

    /// The downward arcs by their upper end, each list by lower end.
    pub fn down(&self) -> Down {
        let (first, head, arc) = self.down_lists();
        Down {
            first: MappedSlice::from_vec(first),
            head: MappedSlice::from_vec(head),
            arc: MappedSlice::from_vec(arc),
        }
    }

    /// Validates every upward structural invariant on `self`:
    /// `rank` is a valid permutation of `0..n`, `up_first` holds monotone CSR
    /// offsets ending at `a`, `up_head` lists are strictly ascending above `x`
    /// and `< n`, `parent` matches `up(x).first()` (guaranteeing acyclicity),
    /// and the upward graph is chordally complete.
    pub fn validate_topology(&self) -> Result<()> {
        let n = self.rank.len();
        let a = self.up_head.len();
        ensure!(self.up_first.len() == n + 1 && self.parent.len() == n, "hierarchy sections of the wrong sizes");
        ensure!(self.up_first[0] == 0 && self.up_first[n] as usize == a, "hierarchy up_first bounds mismatch");
        let mut seen = vec![false; n];
        for &r in self.rank.iter() {
            let ri = r as usize;
            ensure!(ri < n && !std::mem::replace(&mut seen[ri], true), "hierarchy rank is not a valid permutation");
        }
        for x in 0..n {
            let lo = self.up_first[x] as usize;
            let hi = self.up_first[x + 1] as usize;
            ensure!(lo <= hi && hi <= a, "hierarchy up_first not monotone at {x}");
            let mut prev: Option<u32> = None;
            for &y in &self.up_head[lo..hi] {
                ensure!((y as usize) > x && (y as usize) < n, "hierarchy up_head out of range at {x}");
                if let Some(p) = prev {
                    ensure!(y > p, "hierarchy up_head not strictly ascending at {x}");
                }
                prev = Some(y);
            }
            let expected_parent = if lo < hi { self.up_head[lo] } else { NONE };
            ensure!(self.parent[x] == expected_parent, "hierarchy parent mismatch or cycle at {x}");
        }
        // Chordal completion invariant: for every vertex z with upward neighbours,
        // every higher neighbour y above z's lowest upward neighbour (parent) p
        // must also be an upward neighbour of p. Since all z in 0..n are
        // checked, this is equivalent to the full all-pairs clique condition.
        for z in 0..n {
            let nz = self.up(z as u32);
            let Some((&p, rest)) = nz.split_first() else { continue };
            let np = self.up(p);
            let mut k = 0;
            for &y in rest {
                k += np[k..].partition_point(|&w| w < y);
                ensure!(np.get(k) == Some(&y), "hierarchy not chordally complete at {z}: {y} not above parent {p}");
                k += 1;
            }
        }
        Ok(())
    }

    /// Validates every structural invariant on `self` and `down`:
    /// all upward invariants ([`Self::validate_topology`]) plus that `down` is
    /// the exact transpose of `up`.
    pub fn validate(&self, down: &Down) -> Result<()> {
        self.validate_topology()?;
        let n = self.rank.len();
        let a = self.up_head.len();
        ensure!(
            down.first.len() == n + 1 && down.head.len() == a && down.arc.len() == a,
            "hierarchy downward sections of the wrong sizes"
        );
        ensure!(down.first[0] == 0 && down.first[n] as usize == a, "hierarchy down_first bounds mismatch");
        for y in 0..n {
            let lo = down.first[y] as usize;
            let hi = down.first[y + 1] as usize;
            ensure!(lo <= hi && hi <= a, "hierarchy down_first not monotone at {y}");
            let mut prev: Option<u32> = None;
            for i in lo..hi {
                let z = down.head[i];
                let arc = down.arc[i] as usize;
                ensure!((z as usize) < y && arc < a, "hierarchy down entry out of range at {y}");
                if let Some(p) = prev {
                    ensure!(z > p, "hierarchy down_head not strictly ascending at {y}");
                }
                prev = Some(z);
                let zlo = self.up_first[z as usize] as usize;
                let zhi = self.up_first[z as usize + 1] as usize;
                ensure!(
                    arc >= zlo && arc < zhi && self.up_head[arc] as usize == y,
                    "hierarchy down_arc disagrees with up_head at {y}"
                );
            }
        }
        Ok(())
    }

    /// The downward arcs by their upper end: (first, lower end, upward arc
    /// index), each list by lower end.
    fn down_lists(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        let n = self.n_states();
        let mut first = vec![0u32; n + 1];
        for &y in self.up_head.iter() {
            first[y as usize + 1] += 1;
        }
        for i in 0..n {
            first[i + 1] += first[i];
        }
        let mut at = first.clone();
        let mut head = vec![0u32; self.n_arcs()];
        let mut arc = vec![0u32; self.n_arcs()];
        for x in 0..n as u32 {
            for a in self.up_first[x as usize]..self.up_first[x as usize + 1] {
                let y = self.up_head[a as usize] as usize;
                head[at[y] as usize] = x;
                arc[at[y] as usize] = a;
                at[y] += 1;
            }
        }
        (first, head, arc)
    }

    /// Which way each arc can ever carry a path, for any metric on the
    /// union: `up[a]` from its lower end to its upper, `down[a]` back. An
    /// arc is a transition that way, or a path through lower states is (a
    /// lower triangle: down to the lower state, up from it). A boolean
    /// customization; arcs neither way can go are infinite under every
    /// metric, and a direction no path takes needs no weight. Returns the
    /// lower triangles too: what a customization's work grows with.
    pub fn directions(&self, u: &Union) -> (Vec<bool>, Vec<bool>, u64) {
        let a = self.n_arcs();
        let (mut up, mut down) = (vec![false; a], vec![false; a]);
        let arc = |x: u32, y: u32| self.up_first[x as usize] as usize + self.up(x).binary_search(&y).expect("a transition missing from the hierarchy");
        for x in 0..u.n_states() as u32 {
            for &y in u.successors(x) {
                let (rx, ry) = (self.rank[x as usize], self.rank[y as usize]);
                if rx < ry {
                    up[arc(rx, ry)] = true;
                } else if rx > ry {
                    down[arc(ry, rx)] = true;
                }
            }
        }
        let mut triangles = 0u64;
        for z in 0..self.n_states() as u32 {
            let first = self.up_first[z as usize] as usize;
            let n = self.up(z);
            for (i, &x) in n.iter().enumerate() {
                let zx = first + i;
                let ux = self.up_first[x as usize] as usize;
                let nx = self.up(x);
                let mut k = 0;
                for (j, &y) in n.iter().enumerate().skip(i + 1) {
                    // N+(z) is a clique: y is above x, so x reaches it.
                    k += nx[k..].partition_point(|&w| w < y);
                    let (zy, xy) = (first + j, ux + k);
                    triangles += 1;
                    if down[zx] && up[zy] {
                        up[xy] = true;
                    }
                    if down[zy] && up[zx] {
                        down[xy] = true;
                    }
                }
            }
        }
        (up, down, triangles)
    }

    /// The elimination tree's depth: the most states on a path to a root,
    /// and the mean over states.
    pub fn depth(&self) -> (u32, f64) {
        let n = self.n_states();
        let mut depth = vec![0u32; n];
        let (mut max, mut sum) = (0u32, 0u64);
        for h in (0..n).rev() {
            let p = self.parent[h];
            depth[h] = if p == NONE { 1 } else { depth[p as usize] + 1 };
            max = max.max(depth[h]);
            sum += u64::from(depth[h]);
        }
        (max, if n == 0 { 0.0 } else { sum as f64 / n as f64 })
    }

    /// Writes a junction hierarchy's `.hier`, `meta` with its id, format and
    /// counts added; returns its size in bytes.
    pub fn write(&self, path: &Path, meta: &serde_json::Value) -> Result<u64> {
        let down = self.down();
        self.write_with_down(&down, path, meta)
    }

    /// Writes a serving-only junction hierarchy `.hier` (6 sections: `graph_id`,
    /// `rank`, `up_first`, `up_head`, `parent`, `meta`, omitting downward lists
    /// `down_first`/`down_head`/`down_arc`) with `meta["has_down"] = false`.
    /// Ordinary potential queries never touch downward lists, and `self.id()` is
    /// unchanged. Returns its size in bytes.
    pub fn write_serving(&self, path: &Path, meta: &serde_json::Value) -> Result<u64> {
        self.write_inner(None, path, meta)
    }

    /// Writes a junction hierarchy's `.hier` reusing precomputed downward lists
    /// (`down`), avoiding a duplicate downward-topology allocation when callers
    /// already hold `self.down()`.
    pub fn write_with_down(&self, down: &Down, path: &Path, meta: &serde_json::Value) -> Result<u64> {
        let n = self.n_states();
        let a = self.n_arcs();
        ensure!(
            down.first.len() == n + 1 && down.head.len() == a && down.arc.len() == a,
            "hierarchy downward lists of the wrong sizes"
        );
        ensure!(
            down.first[0] == 0 && down.first[n] as usize == a,
            "hierarchy downward CSR boundary offsets mismatch"
        );
        debug_assert!(
            (0..n).all(|y| {
                let lo = down.first[y] as usize;
                let hi = down.first[y + 1] as usize;
                lo <= hi
                    && hi <= a
                    && (lo..hi).all(|i| {
                        let z = down.head[i] as usize;
                        let arc = down.arc[i] as usize;
                        z < y
                            && (i == lo || down.head[i] > down.head[i - 1])
                            && arc < a
                            && arc >= self.up_first[z] as usize
                            && arc < self.up_first[z + 1] as usize
                            && self.up_head[arc] as usize == y
                    })
            }),
            "hierarchy downward lists do not match upward arcs"
        );
        self.write_inner(Some(down), path, meta)
    }

    fn write_inner(&self, down: Option<&Down>, path: &Path, meta: &serde_json::Value) -> Result<u64> {
        let graph_id = meta["graph"]["graph_id"]
            .as_str()
            .and_then(crate::graph::parse_graph_id_hex)
            .context("hierarchy meta missing valid graph.graph_id")?;
        let mut meta = meta.clone();
        meta["format"] = FORMAT.into();
        meta["over"] = "junctions".into();
        meta["id"] = self.id().into();
        meta["junctions"] = self.n_states().into();
        meta["arcs"] = self.n_arcs().into();
        meta["has_down"] = down.is_some().into();
        let meta = serde_json::to_vec(&meta)?;
        fn cast(v: &[u32]) -> &[u8] {
            bytemuck::cast_slice(v)
        }
        let mut secs: Vec<(&str, &[u8])> = Vec::with_capacity(if down.is_some() { 9 } else { 6 });
        secs.push(("graph_id", &graph_id));
        secs.push(("rank", cast(&self.rank)));
        secs.push(("up_first", cast(&self.up_first)));
        secs.push(("up_head", cast(&self.up_head)));
        if let Some(d) = down {
            secs.push(("down_first", cast(&d.first)));
            secs.push(("down_head", cast(&d.head)));
            secs.push(("down_arc", cast(&d.arc)));
        }
        secs.push(("parent", cast(&self.parent)));
        secs.push(("meta", &meta));
        // A section at a time, so the file never doubles in memory.
        let tmp = path.with_extension("hier.partial");
        let _ = std::fs::remove_file(&tmp);
        let mut w = crate::sections::Writer::new(&tmp, MAGIC, secs.len())?;
        for (name, bytes) in secs {
            w.write(name, bytes)?;
        }
        let size = w.finish()?;
        std::fs::rename(&tmp, path).with_context(|| format!("moving {} into place", path.display()))?;
        Ok(size)
    }
}

/// A `.hier` file, mapped: the hierarchy, its optional downward lists and its meta.
pub struct Loaded {
    pub hierarchy: Hierarchy,
    pub down: Option<Down>,
    pub meta: serde_json::Value,
}

impl Loaded {
    /// The hierarchy's id, as its file records it.
    pub fn id(&self) -> &str {
        self.meta["id"].as_str().unwrap_or_default()
    }

    /// Whether the `.hier` file carries downward topology (`down_first`,
    /// `down_head`, `down_arc`).
    pub fn has_down(&self) -> bool {
        self.down.is_some()
    }
}

/// Maximum junction count for automatic full O(N) topology and hash validation
/// during `hierarchy::load`. Larger regional/continental hierarchies validate
/// magic, graph_id, meta, section lengths, and CSR boundary offsets in O(1) so
/// mmap startup stays lazy; call `load_verified` for full O(N) checks.
const DEEP_VERIFY_NODE_LIMIT: usize = 1_000_000;

/// Reads a junction hierarchy's `.hier` made for `g`, mapped in place;
/// refuses one of another format, made for another map, or failing invariant checks.
pub fn load(path: &Path, g: &Graph) -> Result<Loaded> {
    load_inner(path, g, DEEP_VERIFY_NODE_LIMIT, false)
}

/// Like `load`, but always runs full O(N) chordality, stretch-completeness, and
/// topology-hash verification regardless of hierarchy size.
pub fn load_verified(path: &Path, g: &Graph) -> Result<Loaded> {
    load_inner(path, g, DEEP_VERIFY_NODE_LIMIT, true)
}

fn load_inner(path: &Path, g: &Graph, deep_limit: usize, force_deep: bool) -> Result<Loaded> {
    let secs = MappedSections::open(path, MAGIC)?;
    let graph_id = secs.get("graph_id").context("no graph_id")?;
    ensure!(
        graph_id == g.graph_id,
        "{} was made for another map (graph_id mismatch); run `sidewinder hierarchy` again",
        path.display()
    );
    let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("no meta")?)?;
    if meta["format"] != FORMAT || meta["over"] != "junctions" {
        bail!(
            "{} is hierarchy format {}, not {FORMAT}; run `sidewinder hierarchy` again",
            path.display(),
            meta["format"]
        );
    }
    if meta["graph"] != stamp_of(g) {
        bail!("{} was made for another map; run `sidewinder hierarchy` again", path.display());
    }
    let meta_has_down = match meta.get("has_down") {
        None => None,
        Some(serde_json::Value::Bool(b)) => Some(*b),
        Some(other) => bail!("{}: invalid meta has_down: {other}", path.display()),
    };
    let has_down_first = secs.get("down_first").is_some();
    let has_down_head = secs.get("down_head").is_some();
    let has_down_arc = secs.get("down_arc").is_some();
    let down = match (has_down_first, has_down_head, has_down_arc) {
        (true, true, true) => {
            ensure!(
                meta_has_down != Some(false),
                "{}: meta has_down is false but downward sections are present",
                path.display()
            );
            Some(Down {
                first: secs.slice("down_first")?,
                head: secs.slice("down_head")?,
                arc: secs.slice("down_arc")?,
            })
        }
        (false, false, false) => {
            ensure!(
                meta_has_down == Some(false),
                "{}: downward sections are missing without meta has_down = false",
                path.display()
            );
            None
        }
        _ => {
            bail!(
                "{}: partial downward topology sections (down_first={has_down_first}, down_head={has_down_head}, down_arc={has_down_arc}); corrupt .hier",
                path.display()
            );
        }
    };
    let l = Loaded {
        hierarchy: Hierarchy {
            rank: secs.slice("rank")?,
            up_first: secs.slice("up_first")?,
            up_head: secs.slice("up_head")?,
            parent: secs.slice("parent")?,
            original_arcs: 0,
        },
        down,
        meta,
    };
    let h = &l.hierarchy;
    let n = g.n_nodes();
    let a = h.up_head.len();
    ensure!(
        h.rank.len() == n && h.up_first.len() == n + 1 && h.parent.len() == n && l.meta["arcs"] == a,
        "{}: sections of the wrong sizes",
        path.display()
    );
    ensure!(
        h.up_first[0] == 0 && h.up_first[n] as usize == a,
        "{}: invalid CSR boundary offsets",
        path.display()
    );
    if let Some(d) = &l.down {
        ensure!(
            d.first.len() == n + 1 && d.head.len() == a && d.arc.len() == a,
            "{}: downward sections of the wrong sizes",
            path.display()
        );
        ensure!(
            d.first[0] == 0 && d.first[n] as usize == a,
            "{}: invalid downward CSR boundary offsets",
            path.display()
        );
    }
    ensure!(
        l.meta["id"].as_str().is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "{}: invalid hierarchy meta id",
        path.display()
    );
    if force_deep || n <= deep_limit {
        {
            use rayon::prelude::*;
            (0..g.n_edges()).into_par_iter().try_for_each(|e| -> Result<()> {
                let (ra, rb) = (h.rank[g.edge_from(e) as usize], h.rank[g.edge_to(e) as usize]);
                ensure!((ra as usize) < n && (rb as usize) < n, "{}: rank out of range at stretch {e}", path.display());
                if ra != rb {
                    let (lo, hi) = (ra.min(rb) as usize, ra.max(rb));
                    let start = h.up_first[lo] as usize;
                    let end = h.up_first[lo + 1] as usize;
                    let up = (start <= end && end <= a)
                        .then(|| &h.up_head[start..end])
                        .with_context(|| format!("{}: invalid up_first bounds at rank {lo}", path.display()))?;
                    ensure!(up.binary_search(&hi).is_ok(), "{}: stretch {e} missing from hierarchy", path.display());
                }
                Ok(())
            })?;
        }
        match &l.down {
            Some(d) => h.validate(d).with_context(|| format!("{}: invalid hierarchy invariants", path.display()))?,
            None => h
                .validate_topology()
                .with_context(|| format!("{}: invalid hierarchy invariants", path.display()))?,
        }
        ensure!(
            l.meta["id"].as_str() == Some(h.id().as_str()),
            "{}: hierarchy meta id does not match topology",
            path.display()
        );
    }
    Ok(l)
}

/// What identifies the map a hierarchy was made for: the graph's build and
/// its counts. No metric, area or weights version: those are each weights
/// file's (`weights`).
pub fn stamp_of(g: &Graph) -> serde_json::Value {
    serde_json::json!({
        "graph_id": g.graph_id_hex(),
        "built_at": g.meta()["built_at_unix"],
        "nodes": g.n_nodes(),
        "edges": g.n_edges(),
        "via_states": g.via_states.len(),
        "car_via_states": g.car_via_states.len(),
    })
}

/// Contracts the union's states in `order` (`order[h]` is the state with
/// hierarchy id `h`): chordal completion and the elimination tree, in time
/// and memory linear in the arcs made (Dibbelt, Strasser and Wagner, 2016).
/// A state's upward neighbours are its own higher transitions' ends and
/// those of its children in the tree, itself left out.
pub fn contract(u: &Union, order: &[u32]) -> Result<Hierarchy> {
    let n = u.n_states();
    ensure!(order.len() == n, "an order of {} states for {n}", order.len());
    let mut rank = vec![NONE; n];
    for (h, &x) in order.iter().enumerate() {
        ensure!(rank[x as usize] == NONE, "state {x} ordered twice");
        rank[x as usize] = h as u32;
    }
    let pairs = |f: &mut dyn FnMut(u32, u32)| {
        for x in 0..n as u32 {
            for &y in u.successors(x) {
                if y != x {
                    f(rank[x as usize], rank[y as usize]);
                }
            }
        }
    };
    let (up_first, up_head, parent, original_arcs) = complete(n, pairs)?;
    Ok(Hierarchy {
        rank: MappedSlice::from_vec(rank),
        up_first: MappedSlice::from_vec(up_first),
        up_head: MappedSlice::from_vec(up_head),
        parent: MappedSlice::from_vec(parent),
        original_arcs,
    })
}

/// The node-based hierarchy of the junction graph, without turns: the
/// junctions contracted in `order` (`junction_order`'s: `order[h]` is the
/// junction with hierarchy id `h`), each stretch an arc between its ends.
pub fn junction_hierarchy(j: &Junctions, order: &[u32]) -> Result<Hierarchy> {
    let n = j.n_junctions();
    ensure!(order.len() == n, "an order of {} junctions for {n}", order.len());
    let mut rank = vec![NONE; n];
    for (h, &v) in order.iter().enumerate() {
        ensure!(rank[v as usize] == NONE, "junction {v} ordered twice");
        rank[v as usize] = h as u32;
    }
    let pairs = |f: &mut dyn FnMut(u32, u32)| {
        for e in 0..j.n_stretches() {
            let (a, b) = (j.edge_from(e), j.edge_to(e));
            if a != b {
                f(rank[a as usize], rank[b as usize]);
            }
        }
    };
    let (up_first, up_head, parent, original_arcs) = complete(n, pairs)?;
    Ok(Hierarchy {
        rank: MappedSlice::from_vec(rank),
        up_first: MappedSlice::from_vec(up_first),
        up_head: MappedSlice::from_vec(up_head),
        parent: MappedSlice::from_vec(parent),
        original_arcs,
    })
}

/// A state order's junctions, each where the first state arriving at it
/// is (milestone 1b's node-based hierarchy, made from the state union's
/// order); junctions nothing arrives at go last.
pub fn junctions_of_states(u: &Union, order: &[u32]) -> Vec<u32> {
    let mut seen = vec![false; u.n_junctions()];
    let mut out = Vec::with_capacity(u.n_junctions());
    for &x in order {
        let v = u.head(u.physical(x));
        if !std::mem::replace(&mut seen[v as usize], true) {
            out.push(v);
        }
    }
    out.extend((0..u.n_junctions() as u32).filter(|&v| !seen[v as usize]));
    out
}

type Completed = (Vec<u32>, Vec<u32>, Vec<u32>, usize);

/// Chordal completion of `n` ranked vertices, given each original arc (as
/// a pair of ranks, either way round, repeats allowed) by `pairs`: the
/// upward arcs (CSR), each vertex's parent, and the distinct original arcs.
fn complete(n: usize, pairs: impl Fn(&mut dyn FnMut(u32, u32))) -> Result<Completed> {
    // The original arcs by their lower end.
    let mut first = vec![0u32; n + 1];
    pairs(&mut |a, b| first[a.min(b) as usize + 1] += 1);
    for i in 0..n {
        first[i + 1] += first[i];
    }
    let mut low = vec![0u32; first[n] as usize];
    let mut at = first.clone();
    pairs(&mut |a, b| {
        let lo = a.min(b) as usize;
        low[at[lo] as usize] = a.max(b);
        at[lo] += 1;
    });
    drop(at);
    let mut up_first = Vec::with_capacity(n + 1);
    up_first.push(0u32);
    let mut up_head: Vec<u32> = Vec::with_capacity(n * 4);
    let mut parent = vec![NONE; n];
    let mut child = vec![NONE; n];
    let mut sibling = vec![NONE; n];
    let mut mark = vec![NONE; n];
    let mut buf = Vec::new();
    let mut original_arcs = 0;
    for h in 0..n as u32 {
        buf.clear();
        for &y in &low[first[h as usize] as usize..first[h as usize + 1] as usize] {
            if mark[y as usize] != h {
                mark[y as usize] = h;
                buf.push(y);
            }
        }
        original_arcs += buf.len();
        let mut c = child[h as usize];
        while c != NONE {
            for &y in &up_head[up_first[c as usize] as usize..up_first[c as usize + 1] as usize] {
                if y != h && mark[y as usize] != h {
                    mark[y as usize] = h;
                    buf.push(y);
                }
            }
            c = sibling[c as usize];
        }
        buf.sort_unstable();
        if let Some(&p) = buf.first() {
            parent[h as usize] = p;
            sibling[h as usize] = child[p as usize];
            child[p as usize] = h;
        }
        up_head.extend_from_slice(&buf);
        up_first.push(u32::try_from(up_head.len()).context("more than 4 G hierarchy arcs")?);
    }
    Ok((up_first, up_head, parent, original_arcs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_with_down_is_byte_identical_to_write() {
        // 4-node cycle with a diagonal: 0-1-2-3-0 and 0-2.
        let coord = [[0, 0], [1000, 0], [1000, 1000], [0, 1000]];
        let edge_from = [0u32, 1, 2, 3, 0];
        let edge_to = [1u32, 2, 3, 0, 2];
        let first_out = [0u32, 3, 5, 8, 10];
        let arc_de = [0u32, 7, 8, 1, 2, 3, 4, 9, 5, 6];
        let j = Junctions {
            coord: &coord,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let order = junction_order(&j, &OrderParams::default());
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let dir = std::env::temp_dir().join(format!("sw-hier-write-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("a.hier");
        let p2 = dir.join("b.hier");
        let meta = serde_json::json!({
            "graph": { "graph_id": "0123456789abcdef0123456789abcdef" }
        });
        let s1 = h.write(&p1, &meta).unwrap();
        let s2 = h.write_with_down(&down, &p2, &meta).unwrap();
        assert_eq!(s1, s2);
        assert_eq!(std::fs::read(&p1).unwrap(), std::fs::read(&p2).unwrap());

        let bad_down = Down {
            first: MappedSlice::from_vec(vec![0u32; 2]),
            head: MappedSlice::from_vec(Vec::new()),
            arc: MappedSlice::from_vec(Vec::new()),
        };
        assert!(h.write_with_down(&bad_down, &p2, &meta).is_err());

        let mut bad_bounds_first = down.first.to_vec();
        bad_bounds_first[0] = 1;
        let bad_bounds = Down {
            first: MappedSlice::from_vec(bad_bounds_first),
            head: MappedSlice::from_vec(down.head.to_vec()),
            arc: MappedSlice::from_vec(down.arc.to_vec()),
        };
        assert!(h.write_with_down(&bad_bounds, &p2, &meta).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_serving_and_lazy_deep_load_validation() {
        let mut n = crate::test_support::Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_985_000, 380_010_000],
        ]);
        n.edge(0, 1);
        n.edge(0, 2);
        n.edge(1, 3);
        n.edge(2, 3);
        let g = n.build();
        let j = Junctions::of(&g);
        let order = junction_order(&j, &OrderParams::default());
        let h = junction_hierarchy(&j, &order).unwrap();

        let dir = std::env::temp_dir().join(format!("sw-hier-serving-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let full_path = dir.join("full.hier");
        let serving_path = dir.join("serving.hier");
        let meta = serde_json::json!({"graph": stamp_of(&g)});

        let full_bytes = h.write(&full_path, &meta).unwrap();
        let serving_bytes = h.write_serving(&serving_path, &meta).unwrap();
        assert!(serving_bytes < full_bytes, "serving .hier must be smaller than full .hier");

        // Verify exact 6 sections on serving .hier.
        let secs = crate::sections::read(&serving_path, MAGIC).unwrap();
        let mut names: Vec<&str> = secs.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["graph_id", "meta", "parent", "rank", "up_first", "up_head"]);

        // Both lazy (deep_limit = 0, force_deep = false) and deep (force_deep = true) paths work.
        for force_deep in [false, true] {
            let l_full = load_inner(&full_path, &g, 0, force_deep).unwrap();
            assert!(l_full.has_down());
            assert!(l_full.down.is_some());
            assert_eq!(l_full.meta["has_down"], serde_json::json!(true));

            let l_serv = load_inner(&serving_path, &g, 0, force_deep).unwrap();
            assert!(!l_serv.has_down());
            assert!(l_serv.down.is_none());
            assert_eq!(l_serv.meta["has_down"], serde_json::json!(false));
            assert_eq!(l_serv.id(), l_full.id());
            assert_eq!(l_serv.hierarchy.id(), h.id());
        }

        // Legacy full .hier without `meta["has_down"]` stays 100% readable on both paths.
        let full_secs = crate::sections::read(&full_path, MAGIC).unwrap();
        let mut legacy_meta: serde_json::Value = serde_json::from_slice(full_secs["meta"]).unwrap();
        legacy_meta.as_object_mut().unwrap().remove("has_down");
        let legacy_meta_bytes = serde_json::to_vec(&legacy_meta).unwrap();
        let mut legacy_out: Vec<(&str, &[u8])> = full_secs.iter().filter(|(k, _)| k.as_str() != "meta").map(|(k, v)| (k.as_str(), *v)).collect();
        legacy_out.push(("meta", &legacy_meta_bytes));
        let legacy_path = dir.join("legacy.hier");
        crate::sections::write(&legacy_path, MAGIC, &legacy_out).unwrap();
        for force_deep in [false, true] {
            let l_leg = load_inner(&legacy_path, &g, 0, force_deep).unwrap();
            assert!(l_leg.has_down());
            assert_eq!(l_leg.id(), h.id());
        }

        // Partial downward section subsets (1 or 2 of 3) must fail closed on both lazy and deep paths.
        let down_names = ["down_first", "down_head", "down_arc"];
        for mask in 1u8..7u8 {
            let keep = |k: &str| match down_names.iter().position(|&d| d == k) {
                Some(bit) => (mask & (1 << bit)) != 0,
                None => true,
            };
            let partial_secs: Vec<(&str, &[u8])> = full_secs.iter().filter(|(k, _)| keep(k)).map(|(k, v)| (k.as_str(), *v)).collect();
            let p = dir.join(format!("partial-{mask}.hier"));
            crate::sections::write(&p, MAGIC, &partial_secs).unwrap();
            for force_deep in [false, true] {
                assert!(
                    load_inner(&p, &g, 0, force_deep).is_err(),
                    "partial mask {mask:#05b} (force_deep={force_deep}) must fail closed"
                );
            }
        }

        // Contradictory, null, non-bool, or missing (on 6-section) meta["has_down"] must fail closed.
        let write_with_meta = |base: &std::collections::HashMap<String, &[u8]>, label: &str, val: Option<serde_json::Value>| -> PathBuf {
            let mut m: serde_json::Value = serde_json::from_slice(base["meta"]).unwrap();
            match val {
                Some(v) => m["has_down"] = v,
                None => {
                    m.as_object_mut().unwrap().remove("has_down");
                }
            }
            let m_bytes = serde_json::to_vec(&m).unwrap();
            let mut out: Vec<(&str, &[u8])> = base.iter().filter(|(k, _)| k.as_str() != "meta").map(|(k, v)| (k.as_str(), *v)).collect();
            out.push(("meta", &m_bytes));
            let p = dir.join(format!("{label}.hier"));
            crate::sections::write(&p, MAGIC, &out).unwrap();
            p
        };
        let bad_cases = [
            write_with_meta(&secs, "claim-true", Some(serde_json::json!(true))),
            write_with_meta(&full_secs, "claim-false", Some(serde_json::json!(false))),
            write_with_meta(&secs, "serv-omitted", None),
            write_with_meta(&secs, "serv-null", Some(serde_json::Value::Null)),
            write_with_meta(&full_secs, "full-null", Some(serde_json::Value::Null)),
            write_with_meta(&secs, "serv-zero", Some(serde_json::json!(0))),
            write_with_meta(&full_secs, "full-zero", Some(serde_json::json!(0))),
            write_with_meta(&secs, "serv-str-false", Some(serde_json::json!("false"))),
            write_with_meta(&full_secs, "full-str-false", Some(serde_json::json!("false"))),
        ];
        for p in &bad_cases {
            for force_deep in [false, true] {
                assert!(
                    load_inner(p, &g, 0, force_deep).is_err(),
                    "{} (force_deep={force_deep}) must fail closed",
                    p.display()
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
