//! The order: nested dissection of the junction graph by inertial flow
//! (Schild and Sommer, SEA 2015), of the junctions themselves (milestone 2:
//! the node-based hierarchy) or lifted to states (the turn-expanded
//! hierarchy milestone 1 measured).
//!
//! A cell of junctions is projected on four directions (east, north and the
//! two diagonals). For each, its first and last quarter are a flow's sources
//! and sinks, every stretch has capacity one, and the minimum cut found
//! splits the cell; the direction with the cheapest separator wins. The two
//! sides are ordered first, the separator above them, down to cells of
//! `leaf` junctions, which are ordered by minimum degree. Disconnected cells
//! are ordered a piece at a time.
//!
//! On junctions alone (`junction_order`), dead-end trees (`deg <= 1`) are
//! peeled and maximal degree-2 chains are folded before nested dissection runs
//! on the reduced core; each separator is the fewest junctions touching every
//! cut stretch (a minimum vertex cover of the cut), and a leaf's junctions go
//! by minimum degree. Folded dead ends and chains are re-attached locally
//! before their anchor's core block (leaf cell or separator), keeping every
//! separator supernode intact while preserving rank locality. Weighing each
//! junction by its degree instead, as the junction lift weighs it by its
//! arriving states, made 4.6-5.8% more arcs on Missouri and California graphs.
//!
//! Two ways to lift the junction graph's cuts to states (`Lift`):
//!
//! - `Junction`, the design's rule (2.2 step 2): the separator is a set of
//!   junctions (the lightest cover of the cut's stretches), and every state
//!   takes the place of the junction it arrives at.
//! - `Stretch`: the separator is the cut's stretches, both directions and
//!   their clones. A stretch is a state of the expanded graph, so a cut of
//!   the junction graph's stretches is a separator of the states as it is.
//!   The default produces 24-30% fewer arcs, since a cut stretch costs two states and a
//!   separator junction every state arriving at it.
//!
//! Deterministic: every tie is broken by id, and subproblems run in parallel
//! (rayon) but are joined in a fixed order, so any number of threads gives
//! the same order.

use super::{Junctions, Union};
use crate::graph::NONE;
use rayon::prelude::*;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

/// How the junction graph's dissection is lifted to states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lift {
    /// Separators are junctions; a state takes its head junction's place.
    Junction,
    /// Separators are stretches, with their states.
    Stretch,
}

impl Lift {
    pub fn name(self) -> &'static str {
        match self {
            Lift::Junction => "junction",
            Lift::Stretch => "stretch",
        }
    }
    pub fn parse(s: &str) -> Option<Lift> {
        match s {
            "junction" => Some(Lift::Junction),
            "stretch" => Some(Lift::Stretch),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OrderParams {
    /// States only: `junction_order` has no states to lift to.
    pub lift: Lift,
    /// Cells of at most this many junctions are ordered by minimum degree.
    pub leaf: usize,
    /// The share of a cell at each end of a direction held as sources or sinks.
    pub balance: f64,
}

impl Default for OrderParams {
    fn default() -> Self {
        OrderParams {
            lift: Lift::Stretch,
            leaf: 256,
            balance: 0.25,
        }
    }
}

impl OrderParams {
    /// As a turn-expanded hierarchy's measurement records it.
    pub fn meta(&self) -> serde_json::Value {
        serde_json::json!({
            "method": "nested dissection by inertial flow, minimum degree in leaves",
            "lift": self.lift.name(),
            "leaf": self.leaf,
            "balance": self.balance,
            "directions": 4,
        })
    }

    /// As the `.hier` file's meta records a junction order.
    pub fn junction_meta(&self) -> serde_json::Value {
        serde_json::json!({
            "method": "dead-end and degree-2 chain folding with local block re-attachment, nested dissection of core junctions by inertial flow, separators of fewest junctions, minimum degree in leaves",
            "leaf": self.leaf,
            "balance": self.balance,
            "directions": 4,
            "order_version": super::reuse::ORDER_VERSION,
        })
    }

    fn clamped(&self) -> OrderParams {
        OrderParams {
            leaf: self.leaf.max(4),
            balance: self.balance.clamp(0.01, 0.5),
            ..*self
        }
    }
}

/// What a dissection orders.
#[derive(Clone, Copy)]
enum Places<'a> {
    /// The union's states, the junction graph's cuts lifted as said.
    States(&'a Union, Lift),
    /// The junctions themselves.
    Junctions,
}

/// The union's states in the order they are contracted.
pub fn order(u: &Union, p: &OrderParams) -> Vec<u32> {
    let j = u.junctions();
    dissect(&j, Places::States(u, p.lift), Cell::whole(&j), &p.clamped())
}

/// The junctions in the order they are contracted (`p.lift` aside): the
/// node-based hierarchy's, made without any state.
///
/// Peels dead-end trees (`deg <= 1`, capped at `MAX_PEEL_DEPTH` so long
/// dead-end stems bisect to `O(log L)` depth) and collapses maximal degree-2
/// chains (preserving parallel-edge flow capacities and ordering chain
/// interiors by nested bisection) before running nested dissection on the
/// reduced core, stopping recursion when a cell's expanded junction weight
/// (core vertices plus attached dead ends and chains) fits in `p.leaf`.
/// Folded dead ends and chains are re-attached in DFS post-order right before
/// their exact 1-node leaf anchor or indivisible separator block so separator
/// supernodes stay intact while cold-tail rank locality stays tight.
pub fn junction_order(j: &Junctions, p: &OrderParams) -> Vec<u32> {
    let n = j.n_junctions();
    if n == 0 {
        return Vec::new();
    }
    let p = p.clamped();
    let mut folded = fold_junctions(j);
    if folded.peel_order.is_empty() && folded.chain_nodes.is_empty() {
        drop(folded);
        return dissect(j, Places::Junctions, Cell::whole(j), &p);
    }
    let (core_order, block_lens) = if folded.core_to_orig.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let core_weight = compute_core_weight(n, &folded);
        let core_edges = std::mem::take(&mut folded.core_edges);
        let n_core = folded.core_to_orig.len();
        let core_coord: Vec<[i32; 2]> = folded.core_to_orig.iter().map(|&v| j.coord[v as usize]).collect();
        let mut core_deg = vec![0u32; n_core];
        let mut total_m = 0usize;
        for &(u, w, cap) in &core_edges {
            let cu = folded.orig_to_core[u as usize] as usize;
            let cw = folded.orig_to_core[w as usize] as usize;
            core_deg[cu] += cap;
            core_deg[cw] += cap;
            total_m += cap as usize;
        }
        let mut core_first_out = Vec::with_capacity(n_core + 1);
        core_first_out.push(0u32);
        let mut acc = 0u32;
        for &d in &core_deg {
            acc += d;
            core_first_out.push(acc);
        }
        drop(core_deg);
        let mut at = core_first_out[..n_core].to_vec();
        let mut core_from = Vec::with_capacity(total_m);
        let mut core_to = Vec::with_capacity(total_m);
        let mut core_arc_de = vec![0u32; total_m * 2];
        for &(u, w, cap) in &core_edges {
            let cu = folded.orig_to_core[u as usize];
            let cw = folded.orig_to_core[w as usize];
            for _ in 0..cap {
                let e = core_from.len() as u32;
                core_from.push(cu);
                core_to.push(cw);
                core_arc_de[at[cu as usize] as usize] = e * 2;
                at[cu as usize] += 1;
                core_arc_de[at[cw as usize] as usize] = e * 2 + 1;
                at[cw as usize] += 1;
            }
        }
        drop(at);
        drop(core_edges);
        let core_j = Junctions {
            coord: &core_coord,
            first_out: &core_first_out,
            arc_de: &core_arc_de,
            edges: super::JunctionEdges::V4 {
                from: &core_from,
                to: &core_to,
            },
        };
        let res = dissect_blocks(&core_j, Cell::whole(&core_j), &core_weight, &p);
        drop(core_weight);
        res
    };
    reassemble_folded(n, folded, core_order, block_lens)
}

const FOLD_ALIVE: u8 = 0;
const FOLD_PEELED: u8 = 1;
const FOLD_CHAIN: u8 = 2;
const FOLD_CORE: u8 = 3;

/// Maximum peeled dead-end subtree height. Normal cul-de-sacs and residential
/// dead-end trees peel completely with zero fill, while long dead-end stems
/// stop peeling at depth 32, promote the tip to core, and fold the remaining
/// stem into a bisected degree-2 chain with `O(log L)` depth.
const MAX_PEEL_DEPTH: u32 = 32;

/// Estimates each core vertex's expanded junction count (itself + direct
/// peeled dead-end subtrees + split share of incident collapsed chains and
/// their peeled subtrees), so `dissect_blocks` stops when a cell's expanded
/// size fits in `p.leaf` across both dense urban grids and rural dead-end
/// regions (keeping cold tails inside `SWTTCH02`'s 512-record prefetch window).
fn compute_core_weight(n: usize, folded: &Folded) -> Vec<u32> {
    let n_core = folded.core_to_orig.len();
    if folded.peel_order.is_empty() {
        let mut weight = vec![1u32; n_core];
        for (ci, &(u, w)) in folded.chain_ends.iter().enumerate() {
            let sz = folded.chain_first[ci + 1] - folded.chain_first[ci];
            let cu = folded.orig_to_core[u as usize] as usize;
            let cw = folded.orig_to_core[w as usize] as usize;
            if cu == cw {
                weight[cu] = weight[cu].saturating_add(sz);
            } else {
                let half = sz / 2;
                weight[cu] = weight[cu].saturating_add(sz - half);
                weight[cw] = weight[cw].saturating_add(half);
            }
        }
        return weight;
    }

    let mut sub = vec![1u32; n];
    // `peel_order` is leaves-first (bottom-up), so forward iteration
    // accumulates complete subtree sizes into each peel parent.
    for &v in &folded.peel_order {
        let pp = folded.peel_parent[v as usize];
        if pp != NONE {
            sub[pp as usize] = sub[pp as usize].saturating_add(sub[v as usize]);
        }
    }
    let mut weight = Vec::with_capacity(n_core);
    for &orig in &folded.core_to_orig {
        weight.push(sub[orig as usize]);
    }
    for (ci, &(u, w)) in folded.chain_ends.iter().enumerate() {
        let lo = folded.chain_first[ci] as usize;
        let hi = folded.chain_first[ci + 1] as usize;
        let mut sz = 0u32;
        for &c in &folded.chain_nodes[lo..hi] {
            sz = sz.saturating_add(sub[c as usize]);
        }
        let cu = folded.orig_to_core[u as usize] as usize;
        let cw = folded.orig_to_core[w as usize] as usize;
        if cu == cw {
            weight[cu] = weight[cu].saturating_add(sz);
        } else {
            let half = sz / 2;
            weight[cu] = weight[cu].saturating_add(sz - half);
            weight[cw] = weight[cw].saturating_add(half);
        }
    }
    weight
}

/// Result of dead-end peeling and maximal degree-2 chain folding before
/// nested dissection of the reduced core.
struct Folded {
    peel_parent: Vec<u32>,
    peel_order: Vec<u32>,
    chain_first: Vec<u32>,
    chain_nodes: Vec<u32>,
    chain_ends: Vec<(u32, u32)>,
    core_to_orig: Vec<u32>,
    orig_to_core: Vec<u32>,
    core_edges: Vec<(u32, u32, u32)>,
}

/// Peels dead-end trees (`deg <= 1` by unique neighbor, ignoring self-loops,
/// capped at `MAX_PEEL_DEPTH`) and collapses maximal degree-2 chains while
/// preserving parallel-edge flow capacities (`min` multiplicity along each
/// chain, and multiple chains between the same core endpoints adding separate
/// core edges).
fn fold_junctions(j: &Junctions) -> Folded {
    let n = j.n_junctions();

    // Build loopless unique-neighbor adjacency lists (sorted ascending per
    // vertex) with exact parallel-edge multiplicities.
    let mut s_first = Vec::with_capacity(n + 1);
    s_first.push(0u32);
    let mut s_adj = Vec::with_capacity(j.arc_de.len());
    let mut s_cap = Vec::with_capacity(j.arc_de.len());
    let mut scratch: Vec<u32> = Vec::with_capacity(16);
    for v in 0..n as u32 {
        let arcs = j.out_arcs(v);
        match arcs.len() {
            0 => {}
            1 => {
                let w = j.head(arcs[0]);
                if w != v {
                    s_adj.push(w);
                    s_cap.push(1);
                }
            }
            2 => {
                let w0 = j.head(arcs[0]);
                let w1 = j.head(arcs[1]);
                match (w0 != v, w1 != v) {
                    (false, false) => {}
                    (true, false) => {
                        s_adj.push(w0);
                        s_cap.push(1);
                    }
                    (false, true) => {
                        s_adj.push(w1);
                        s_cap.push(1);
                    }
                    (true, true) => {
                        if w0 == w1 {
                            s_adj.push(w0);
                            s_cap.push(2);
                        } else if w0 < w1 {
                            s_adj.push(w0);
                            s_cap.push(1);
                            s_adj.push(w1);
                            s_cap.push(1);
                        } else {
                            s_adj.push(w1);
                            s_cap.push(1);
                            s_adj.push(w0);
                            s_cap.push(1);
                        }
                    }
                }
            }
            _ => {
                scratch.clear();
                for &de in arcs {
                    let w = j.head(de);
                    if w != v {
                        scratch.push(w);
                    }
                }
                scratch.sort_unstable();
                let mut i = 0;
                while i < scratch.len() {
                    let w = scratch[i];
                    let mut cnt = 1u32;
                    i += 1;
                    while i < scratch.len() && scratch[i] == w {
                        cnt += 1;
                        i += 1;
                    }
                    s_adj.push(w);
                    s_cap.push(cnt);
                }
            }
        }
        s_first.push(s_adj.len() as u32);
    }
    drop(scratch);

    // Step 1: Peel dead-end trees (unique-neighbor degree <= 1), bounded to
    // `MAX_PEEL_DEPTH` so long dead-end stems stop peeling and bisect as chains.
    let mut deg: Vec<u32> = (0..n).map(|v| s_first[v + 1] - s_first[v]).collect();
    let mut state = vec![FOLD_ALIVE; n];
    let mut peel_parent = vec![NONE; n];
    let mut peel_depth = vec![1u32; n];
    let mut peel_order: Vec<u32> = Vec::new();
    let mut queue: Vec<u32> = Vec::new();
    for v in 0..n as u32 {
        if deg[v as usize] <= 1 {
            queue.push(v);
        }
    }
    let mut qhead = 0usize;
    while qhead < queue.len() {
        let v = queue[qhead];
        qhead += 1;
        if state[v as usize] != FOLD_ALIVE || peel_depth[v as usize] > MAX_PEEL_DEPTH {
            continue;
        }
        state[v as usize] = FOLD_PEELED;
        let mut parent = NONE;
        let lo = s_first[v as usize] as usize;
        let hi = s_first[v as usize + 1] as usize;
        for &w in &s_adj[lo..hi] {
            if state[w as usize] == FOLD_ALIVE {
                debug_assert_eq!(parent, NONE, "peeled vertex {v} had >1 live neighbor");
                parent = w;
            }
        }
        peel_parent[v as usize] = parent;
        peel_order.push(v);
        if parent != NONE {
            let next_depth = peel_depth[v as usize] + 1;
            let pd = &mut peel_depth[parent as usize];
            if next_depth > *pd {
                *pd = next_depth;
            }
            let d = &mut deg[parent as usize];
            *d -= 1;
            if *d == 1 && *pd <= MAX_PEEL_DEPTH {
                queue.push(parent);
            }
        }
    }
    drop(queue);
    drop(peel_depth);

    // Step 2: Promote every remaining alive vertex with live degree != 2
    // (normal deg >= 3 junctions plus any deg <= 1 vertices stopped by
    // MAX_PEEL_DEPTH) to core, then collapse maximal degree-2 chains.
    for v in 0..n {
        if state[v] == FOLD_ALIVE && deg[v] != 2 {
            state[v] = FOLD_CORE;
        }
    }
    drop(deg);

    let step_deg2 = |cur: u32, prev: u32, state: &[u8]| -> (u32, u32) {
        let lo = s_first[cur as usize] as usize;
        let hi = s_first[cur as usize + 1] as usize;
        for idx in lo..hi {
            let w = s_adj[idx];
            if w != prev && state[w as usize] != FOLD_PEELED {
                return (w, s_cap[idx]);
            }
        }
        unreachable!("degree-2 vertex {cur} missing second live neighbor from {prev}");
    };

    let mut chain_first: Vec<u32> = vec![0];
    let mut chain_nodes: Vec<u32> = Vec::new();
    let mut chain_ends: Vec<(u32, u32)> = Vec::new();
    let mut core_edges: Vec<(u32, u32, u32)> = Vec::new();

    // 2a: Direct core-core edges and maximal degree-2 chains between core vertices.
    for u in 0..n as u32 {
        if state[u as usize] != FOLD_CORE {
            continue;
        }
        let lo = s_first[u as usize] as usize;
        let hi = s_first[u as usize + 1] as usize;
        for idx in lo..hi {
            let w = s_adj[idx];
            let st = state[w as usize];
            if st == FOLD_CORE {
                if u < w {
                    core_edges.push((u, w, s_cap[idx]));
                }
            } else if st == FOLD_ALIVE {
                let mut prev = u;
                let mut cur = w;
                let mut min_cap = s_cap[idx];
                loop {
                    state[cur as usize] = FOLD_CHAIN;
                    chain_nodes.push(cur);
                    let (next, c) = step_deg2(cur, prev, &state);
                    min_cap = min_cap.min(c);
                    prev = cur;
                    cur = next;
                    if state[cur as usize] == FOLD_CORE {
                        break;
                    }
                    debug_assert_eq!(state[cur as usize], FOLD_ALIVE);
                }
                debug_assert!(u <= cur);
                chain_ends.push((u, cur));
                chain_first.push(chain_nodes.len() as u32);
                if u != cur {
                    core_edges.push((u, cur, min_cap));
                }
            }
        }
    }

    // 2b: Isolated degree-2 rings (cycles of length >= 3): promote the
    // lowest-ID vertex as a deterministic core anchor and fold the rest.
    for u in 0..n as u32 {
        if state[u as usize] != FOLD_ALIVE {
            continue;
        }
        state[u as usize] = FOLD_CORE;
        let lo = s_first[u as usize] as usize;
        let hi = s_first[u as usize + 1] as usize;
        let mut first_nbr = NONE;
        for &w in &s_adj[lo..hi] {
            if state[w as usize] == FOLD_ALIVE {
                first_nbr = w;
                break;
            }
        }
        debug_assert_ne!(first_nbr, NONE, "isolated ring vertex {u} missing live neighbor");
        let mut prev = u;
        let mut cur = first_nbr;
        loop {
            state[cur as usize] = FOLD_CHAIN;
            chain_nodes.push(cur);
            let (next, _) = step_deg2(cur, prev, &state);
            prev = cur;
            cur = next;
            if cur == u {
                break;
            }
            debug_assert_eq!(state[cur as usize], FOLD_ALIVE);
        }
        chain_ends.push((u, u));
        chain_first.push(chain_nodes.len() as u32);
    }
    debug_assert!(state.iter().all(|&s| s != FOLD_ALIVE));
    drop(s_first);
    drop(s_adj);
    drop(s_cap);

    let n_core = state.iter().filter(|&&s| s == FOLD_CORE).count();
    let mut core_to_orig: Vec<u32> = Vec::with_capacity(n_core);
    let mut orig_to_core: Vec<u32> = vec![NONE; n];
    for v in 0..n as u32 {
        if state[v as usize] == FOLD_CORE {
            orig_to_core[v as usize] = core_to_orig.len() as u32;
            core_to_orig.push(v);
        }
    }
    drop(state);

    if peel_order.is_empty() {
        peel_parent = Vec::new();
    }
    peel_order.shrink_to_fit();
    chain_first.shrink_to_fit();
    chain_nodes.shrink_to_fit();
    chain_ends.shrink_to_fit();

    Folded {
        peel_parent,
        peel_order,
        chain_first,
        chain_nodes,
        chain_ends,
        core_to_orig,
        orig_to_core,
        core_edges,
    }
}

/// Minimum original vertex ID inside the peeled subtree rooted at `v`
/// (bounded depth `<= MAX_PEEL_DEPTH`).
fn subtree_min_id(v: u32, pc_first: &[u32], pc_child: &[u32]) -> u32 {
    let mut min_id = v;
    let lo = pc_first[v as usize] as usize;
    let hi = pc_first[v as usize + 1] as usize;
    for &c in &pc_child[lo..hi] {
        min_id = min_id.min(subtree_min_id(c, pc_first, pc_child));
    }
    min_id
}

/// Emits every peeled descendant of `p` (excluding `p`) in DFS post-order so
/// every cul-de-sac subtree is contiguous and strictly below its peel parent
/// (`0` fill; recursion depth `<= MAX_PEEL_DEPTH`).
fn emit_peel_children(p: u32, pc_first: &[u32], pc_child: &[u32], out: &mut Vec<u32>) {
    if pc_first.is_empty() {
        return;
    }
    let lo = pc_first[p as usize] as usize;
    let hi = pc_first[p as usize + 1] as usize;
    for &c in &pc_child[lo..hi] {
        emit_peel_children(c, pc_first, pc_child, out);
        out.push(c);
    }
}

/// Emits a degree-2 chain in balanced nested-bisection order (midpoint last,
/// recursing on left and right halves, keeping elimination-tree depth
/// `floor(log2(L)) + 1` and upward degree at most 2), emitting any peeled
/// dead-end subtrees attached to each chain vertex immediately before it.
fn emit_chain_bisect_with_peels(nodes: &[u32], pc_first: &[u32], pc_child: &[u32], out: &mut Vec<u32>) {
    if nodes.is_empty() {
        return;
    }
    let mid = nodes.len() / 2;
    emit_chain_bisect_with_peels(&nodes[..mid], pc_first, pc_child, out);
    emit_chain_bisect_with_peels(&nodes[mid + 1..], pc_first, pc_child, out);
    let v = nodes[mid];
    emit_peel_children(v, pc_first, pc_child, out);
    out.push(v);
}

/// Re-attaches peeled dead-end trees (in DFS post-order) and collapsed
/// degree-2 chains right before their exact 1-node leaf anchor or indivisible
/// separator block, keeping separator supernodes intact while minimizing cold
/// parent jump distances.
fn reassemble_folded(n: usize, folded: Folded, core_order: Vec<u32>, block_lens: Vec<u32>) -> Vec<u32> {
    let Folded {
        peel_parent,
        peel_order,
        chain_first,
        chain_nodes,
        chain_ends,
        core_to_orig,
        orig_to_core,
        core_edges: _,
    } = folded;
    let n_core = core_to_orig.len();
    let n_blocks = block_lens.len();
    debug_assert_eq!(core_order.len(), n_core);

    // Map each core vertex to its core rank and owning core block.
    let mut core_rank = vec![0u32; n_core];
    let mut core_block = vec![0u32; n_core];
    let mut off = 0usize;
    for (b, &len) in block_lens.iter().enumerate() {
        let end = off + len as usize;
        for (r, &cu) in core_order[off..end].iter().enumerate() {
            core_rank[cu as usize] = (off + r) as u32;
            core_block[cu as usize] = b as u32;
        }
        off = end;
    }
    debug_assert_eq!(off, n_core);

    // Attach every chain to the core block of its lower-ranked core endpoint.
    let n_chains = chain_ends.len();
    let mut chain_block = vec![0u32; n_chains];
    for (ci, &(u, w)) in chain_ends.iter().enumerate() {
        let cu = orig_to_core[u as usize] as usize;
        let cw = orig_to_core[w as usize] as usize;
        let anchor = if core_rank[cu] <= core_rank[cw] { cu } else { cw };
        chain_block[ci] = core_block[anchor];
    }
    drop(core_rank);
    drop(core_block);
    drop(orig_to_core);
    drop(chain_ends);

    // Bucket chains by core block in deterministic chain ID order.
    let mut ch_bucket_first = vec![0u32; n_blocks + 1];
    for &b in &chain_block {
        ch_bucket_first[b as usize + 1] += 1;
    }
    for b in 0..n_blocks {
        ch_bucket_first[b + 1] += ch_bucket_first[b];
    }
    let mut ch_at = ch_bucket_first[..n_blocks].to_vec();
    let mut ch_bucket_ids = vec![0u32; n_chains];
    for (ci, &b) in chain_block.iter().enumerate() {
        let idx = ch_at[b as usize] as usize;
        ch_bucket_ids[idx] = ci as u32;
        ch_at[b as usize] += 1;
    }
    drop(ch_at);
    drop(chain_block);

    // Build peeled-children CSR (skipped completely when no vertices peeled).
    let (pc_first, pc_child, iso_roots) = if peel_order.is_empty() {
        drop(peel_parent);
        drop(peel_order);
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        let mut pc_first = vec![0u32; n + 1];
        let mut iso_roots: Vec<u32> = Vec::new();
        for &v in &peel_order {
            let p = peel_parent[v as usize];
            if p == NONE {
                iso_roots.push(v);
            } else {
                pc_first[p as usize + 1] += 1;
            }
        }
        for i in 0..n {
            pc_first[i + 1] += pc_first[i];
        }
        let mut pc_at = pc_first[..n].to_vec();
        let mut pc_child = vec![0u32; pc_first[n] as usize];
        for &v in &peel_order {
            let p = peel_parent[v as usize];
            if p != NONE {
                let idx = pc_at[p as usize] as usize;
                pc_child[idx] = v;
                pc_at[p as usize] += 1;
            }
        }
        drop(pc_at);
        drop(peel_parent);
        drop(peel_order);
        let mut iso_keyed: Vec<(u32, u32)> = iso_roots.into_iter().map(|r| (subtree_min_id(r, &pc_first, &pc_child), r)).collect();
        iso_keyed.sort_unstable();
        (pc_first, pc_child, iso_keyed)
    };

    let mut out = Vec::with_capacity(n);
    for (_, r) in iso_roots {
        emit_peel_children(r, &pc_first, &pc_child, &mut out);
        out.push(r);
    }

    let mut core_off = 0usize;
    for (b, &len) in block_lens.iter().enumerate() {
        let end = core_off + len as usize;
        // 1. Chains anchored at this core block (each chain vertex emits its
        //    attached peeled dead-end subtrees immediately before itself).
        for &ci in &ch_bucket_ids[ch_bucket_first[b] as usize..ch_bucket_first[b + 1] as usize] {
            let lo = chain_first[ci as usize] as usize;
            let hi = chain_first[ci as usize + 1] as usize;
            emit_chain_bisect_with_peels(&chain_nodes[lo..hi], &pc_first, &pc_child, &mut out);
        }
        // 2. Peeled dead-end subtrees attached directly to core vertices in
        //    this block (right before the exact vertex in 1-node leaf blocks,
        //    or before s_0 in indivisible separator blocks).
        if !pc_first.is_empty() {
            for &cu in &core_order[core_off..end] {
                let u = core_to_orig[cu as usize];
                emit_peel_children(u, &pc_first, &pc_child, &mut out);
            }
        }
        // 3. The core block itself.
        for &cu in &core_order[core_off..end] {
            out.push(core_to_orig[cu as usize]);
        }
        core_off = end;
    }
    debug_assert_eq!(out.len(), n);
    out
}

/// Junctions a saved order doesn't know (`ids`, ascending), ordered in
/// pieces: the stretches between them split them into connected pieces,
/// numbered from each one's lowest junction, and each is ordered as
/// `junction_order` orders a cell (nested dissection, minimum degree in
/// leaves, its neighbours outside the piece counted). `reuse` places each
/// piece below the known junctions it touches.
pub(super) fn junction_pieces(j: &Junctions, ids: Vec<u32>, p: &OrderParams) -> Vec<Vec<u32>> {
    let p = p.clamped();
    let cell = Cell::of(j, ids);
    if cell.n() == 0 {
        return Vec::new();
    }
    let (comp, count) = cell.components();
    let pieces = cell.split(&comp, count);
    drop(cell);
    pieces.into_par_iter().map(|c| dissect(j, Places::Junctions, c, &p)).collect()
}

/// Junctions with their stretches between them, by local id; local ids
/// follow global ids. Each stretch appears at both its ends, `twin` linking
/// the two entries.
struct Cell {
    ids: Vec<u32>,
    first: Vec<u32>,
    adj: Vec<u32>,
    de: Vec<u32>,
    twin: Vec<u32>,
}

impl Cell {
    fn whole(j: &Junctions) -> Cell {
        let de = j.arc_de.to_vec();
        let mut pos = vec![NONE; j.n_stretches() * 2];
        for (i, &d) in de.iter().enumerate() {
            pos[d as usize] = i as u32;
        }
        Cell {
            ids: (0..j.n_junctions() as u32).collect(),
            first: j.first_out.to_vec(),
            adj: de.iter().map(|&d| j.head(d)).collect(),
            twin: de.iter().map(|&d| pos[(d ^ 1) as usize]).collect(),
            de,
        }
    }

    /// The junctions `ids` (ascending) and the stretches between two of them.
    fn of(j: &Junctions, ids: Vec<u32>) -> Cell {
        let (mut first, mut adj, mut de) = (vec![0u32], Vec::new(), Vec::new());
        for &v in &ids {
            for &d in j.out_arcs(v) {
                if let Ok(b) = ids.binary_search(&j.head(d)) {
                    adj.push(b as u32);
                    de.push(d);
                }
            }
            first.push(adj.len() as u32);
        }
        // Each entry's twin: the same stretch the other way, at its far end.
        let twin = (0..adj.len())
            .map(|i| {
                let w = adj[i] as usize;
                let r = first[w] as usize..first[w + 1] as usize;
                de[r.clone()].iter().position(|&d| d == de[i] ^ 1).map_or(NONE, |k| (r.start + k) as u32)
            })
            .collect();
        Cell { ids, first, adj, de, twin }
    }

    fn n(&self) -> usize {
        self.ids.len()
    }

    fn entries(&self, v: usize) -> Range<usize> {
        self.first[v] as usize..self.first[v + 1] as usize
    }

    /// The cells of each part: the junctions with `part[v] == k`, and the
    /// stretches between two of them. `NONE` leaves a junction out.
    fn split(&self, part: &[u32], parts: usize) -> Vec<Cell> {
        let mut local = vec![NONE; self.n()];
        let mut cells: Vec<Cell> = (0..parts)
            .map(|_| Cell {
                ids: Vec::new(),
                first: vec![0],
                adj: Vec::new(),
                de: Vec::new(),
                twin: Vec::new(),
            })
            .collect();
        for v in 0..self.n() {
            if part[v] != NONE {
                let c = &mut cells[part[v] as usize];
                local[v] = c.ids.len() as u32;
                c.ids.push(self.ids[v]);
            }
        }
        let mut entry = vec![NONE; self.adj.len()];
        for v in 0..self.n() {
            let k = part[v];
            if k == NONE {
                continue;
            }
            let c = &mut cells[k as usize];
            for i in self.entries(v) {
                let w = self.adj[i] as usize;
                if part[w] == k {
                    entry[i] = c.adj.len() as u32;
                    c.adj.push(local[w]);
                    c.de.push(self.de[i]);
                    c.twin.push(self.twin[i]);
                }
            }
            c.first.push(c.adj.len() as u32);
        }
        for c in &mut cells {
            for t in &mut c.twin {
                *t = entry[*t as usize];
            }
        }
        cells
    }

    /// Each junction's connected piece, numbered from the lowest junction.
    fn components(&self) -> (Vec<u32>, usize) {
        let mut comp = vec![NONE; self.n()];
        let mut count = 0;
        let mut stack = Vec::new();
        for s in 0..self.n() {
            if comp[s] != NONE {
                continue;
            }
            comp[s] = count;
            stack.push(s);
            while let Some(v) = stack.pop() {
                for i in self.entries(v) {
                    let w = self.adj[i] as usize;
                    if comp[w] == NONE {
                        comp[w] = count;
                        stack.push(w);
                    }
                }
            }
            count += 1;
        }
        (comp, count as usize)
    }
}

fn dissect(j: &Junctions, places: Places, cell: Cell, p: &OrderParams) -> Vec<u32> {
    if cell.n() <= p.leaf {
        return leaf(j, places, &cell, p);
    }
    let (comp, count) = cell.components();
    if count > 1 {
        let pieces = cell.split(&comp, count);
        drop(cell);
        return pieces.into_par_iter().map(|c| dissect(j, places, c, p)).collect::<Vec<_>>().concat();
    }
    let cut = best_cut(j, places, &cell, p);
    let mut separator = Vec::new();
    let part: Vec<u32> = match places {
        Places::States(u, Lift::Stretch) => {
            let mut stretches: Vec<u32> = cut.entries.iter().map(|&i| cell.de[i as usize] >> 1).collect();
            stretches.sort_unstable();
            for s in stretches {
                u.stretch_states(s, &mut separator);
            }
            cut.source.iter().map(|&s| if s { 0 } else { 1 }).collect()
        }
        Places::States(_, Lift::Junction) | Places::Junctions => {
            let mut junctions: Vec<u32> = cut.cover.iter().map(|&v| cell.ids[v as usize]).collect();
            junctions.sort_unstable();
            match places {
                Places::States(u, _) => {
                    for v in junctions {
                        u.arrivals(v, &mut separator);
                    }
                }
                Places::Junctions => separator = junctions,
            }
            let mut part: Vec<u32> = cut.source.iter().map(|&s| if s { 0 } else { 1 }).collect();
            for &v in &cut.cover {
                part[v as usize] = NONE;
            }
            part
        }
    };
    let mut sides = cell.split(&part, 2);
    drop(cell);
    let (b, a) = (sides.pop().unwrap(), sides.pop().unwrap());
    let (mut out, rest) = rayon::join(|| dissect(j, places, a, p), || dissect(j, places, b, p));
    out.extend(rest);
    out.extend(separator);
    out
}

/// Nested dissection of junctions returning the core order together with
/// block lengths: recursion stops when a cell has `<= 4` core vertices or
/// total expanded weight `<= p.leaf` (since every `weight[v] >= 1`, this also
/// caps core leaf size at `p.leaf`). Each leaf vertex is emitted as a 1-node
/// block (so leaf-anchored dead ends and chains land immediately before their
/// exact anchor), while each separator (`cut.cover`) is emitted as one
/// indivisible contiguous block so separator supernodes stay unsplit.
fn dissect_blocks(j: &Junctions, cell: Cell, weight: &[u32], p: &OrderParams) -> (Vec<u32>, Vec<u32>) {
    let cell_w: u64 = cell.ids.iter().map(|&cu| u64::from(weight[cu as usize])).sum();
    if cell.n() <= 4 || cell_w <= p.leaf as u64 {
        let out = junction_min_degree(j, &cell);
        let lens = vec![1u32; out.len()];
        return (out, lens);
    }
    let (comp, count) = cell.components();
    if count > 1 {
        let pieces = cell.split(&comp, count);
        drop(cell);
        let parts: Vec<(Vec<u32>, Vec<u32>)> = pieces.into_par_iter().map(|c| dissect_blocks(j, c, weight, p)).collect();
        let total_nodes: usize = parts.iter().map(|(o, _)| o.len()).sum();
        let total_blocks: usize = parts.iter().map(|(_, l)| l.len()).sum();
        let mut out = Vec::with_capacity(total_nodes);
        let mut lens = Vec::with_capacity(total_blocks);
        for (o, l) in parts {
            out.extend(o);
            lens.extend(l);
        }
        return (out, lens);
    }
    let cut = best_cut(j, Places::Junctions, &cell, p);
    let mut separator: Vec<u32> = cut.cover.iter().map(|&v| cell.ids[v as usize]).collect();
    separator.sort_unstable();
    let mut part: Vec<u32> = cut.source.iter().map(|&s| if s { 0 } else { 1 }).collect();
    for &v in &cut.cover {
        part[v as usize] = NONE;
    }
    let mut sides = cell.split(&part, 2);
    drop(cell);
    let (b, a) = (sides.pop().unwrap(), sides.pop().unwrap());
    let ((mut out, mut lens), (rest, rest_lens)) = rayon::join(|| dissect_blocks(j, a, weight, p), || dissect_blocks(j, b, weight, p));
    out.extend(rest);
    lens.extend(rest_lens);
    if !separator.is_empty() {
        lens.push(separator.len() as u32);
        out.extend(separator);
    }
    (out, lens)
}

/// A cell's split: the junctions on the sources' side, the entries from
/// there across the cut, and for `Lift::Junction` the separator junctions.
struct Cut {
    source: Vec<bool>,
    entries: Vec<u32>,
    cover: Vec<u32>,
    /// States in the separator (stretches for `Lift::Stretch`).
    cost: u64,
    /// Junctions on the larger side: the tie-break.
    larger: usize,
}

/// Assigns the `q` smallest keys as `SOURCE` and the `q` largest as `SINK`
/// (`SINK` winning any overlap when `2 * q > n`), breaking ties by vertex id.
/// Bit-identical to sorting `0..n` by `(key[x], x)` and marking `[..q]` then
/// `[n - q..]`, in linear time via `select_nth_unstable_by`.
fn partition_roles(key: &[f64], q: usize) -> Vec<u8> {
    let n = key.len();
    let mut role = vec![0u8; n];
    if n == 0 || q == 0 {
        return role;
    }
    if q >= n {
        role.fill(SINK);
        return role;
    }
    let cmp = |&x: &u32, &y: &u32| key[x as usize].total_cmp(&key[y as usize]).then(x.cmp(&y));
    let mut by: Vec<u32> = (0..n as u32).collect();
    if q >= n - q {
        let split = n - q;
        by.select_nth_unstable_by(split, cmp);
        for &v in &by[..split] {
            role[v as usize] = SOURCE;
        }
        for &v in &by[split..] {
            role[v as usize] = SINK;
        }
    } else {
        by.select_nth_unstable_by(q, cmp);
        for &v in &by[..q] {
            role[v as usize] = SOURCE;
        }
        by[q..].select_nth_unstable_by(n - 2 * q, cmp);
        for &v in &by[n - q..] {
            role[v as usize] = SINK;
        }
    }
    role
}

/// Provable upper bound on the edge-cut flow achievable by any separator of
/// cost at most `cost`, used to abort Dinic early without affecting the
/// winning direction or tie-breaking:
/// - `Places::States(_, Lift::Stretch)`: `cost == entries.len() == flow` (exact).
/// - `Places::States(u, Lift::Junction)`: each vertex weight `arriving(u, v)` is
///   at least `cell.entries(v).len()`, so `cost >= entries.len() == flow`.
/// - `Places::Junctions`: a vertex cover of size `k` touches at most the sum
///   of the `k` largest vertex degrees in the cell.
enum DegreeBound {
    Exact,
    Histogram(Vec<usize>),
    MaxDeg(u64),
}

impl DegreeBound {
    fn of(places: Places, cell: &Cell) -> DegreeBound {
        match places {
            Places::States(..) => DegreeBound::Exact,
            Places::Junctions => {
                let n = cell.n();
                let mut max_d = 0usize;
                for v in 0..n {
                    max_d = max_d.max(cell.entries(v).len());
                }
                if max_d > 1024 {
                    return DegreeBound::MaxDeg(max_d as u64);
                }
                let mut hist = vec![0usize; max_d + 1];
                for v in 0..n {
                    hist[cell.entries(v).len()] += 1;
                }
                DegreeBound::Histogram(hist)
            }
        }
    }

    fn flow_upper_bound(&self, cost: u64) -> u64 {
        match self {
            DegreeBound::Exact => cost,
            DegreeBound::MaxDeg(d) => cost.saturating_mul(*d),
            DegreeBound::Histogram(hist) => {
                let mut remaining = cost;
                let mut sum = 0u64;
                for (d, &count) in hist.iter().enumerate().rev() {
                    if remaining == 0 {
                        break;
                    }
                    let take = remaining.min(count as u64);
                    sum = sum.saturating_add(take.saturating_mul(d as u64));
                    remaining -= take;
                }
                sum
            }
        }
    }
}

fn best_cut(j: &Junctions, places: Places, cell: &Cell, p: &OrderParams) -> Cut {
    let n = cell.n();
    let lat = cell.ids.iter().map(|&v| f64::from(j.coord[v as usize][1])).sum::<f64>() / n as f64 * 1e-7;
    let k = lat.to_radians().cos();
    let d = std::f64::consts::FRAC_1_SQRT_2;
    let directions = [[1.0, 0.0], [0.0, 1.0], [d, d], [d, -d]];
    let q = ((n as f64 * p.balance) as usize).max(1);
    let bound = DegreeBound::of(places, cell);
    let best_flow_limit = AtomicU64::new(u64::MAX);
    let cuts: Vec<Option<Cut>> = (0..4)
        .into_par_iter()
        .map(|i| {
            let [a, b] = directions[i];
            let key: Vec<f64> = cell
                .ids
                .iter()
                .map(|&v| {
                    let c = j.coord[v as usize];
                    (f64::from(c[0]) * k) * a + f64::from(c[1]) * b
                })
                .collect();
            let role = partition_roles(&key, q);
            drop(key);
            let cut = cut_between(places, cell, &role, Some(&best_flow_limit))?;
            // Strict `>` pruning guarantees every direction tied for minimum
            // cost survives, so `(cost, larger, dir_idx)` tie-breaking stays
            // bit-identical across thread schedules.
            best_flow_limit.fetch_min(bound.flow_upper_bound(cut.cost), Ordering::Relaxed);
            Some(cut)
        })
        .collect();
    cuts.into_iter().flatten().min_by_key(|c| (c.cost, c.larger)).unwrap()
}

const SOURCE: u8 = 1;
const SINK: u8 = 2;

fn cut_between(places: Places, cell: &Cell, role: &[u8], limit: Option<&AtomicU64>) -> Option<Cut> {
    let source = source_side(cell, role, limit)?;
    let mut entries = Vec::new();
    for v in 0..cell.n() {
        if source[v] {
            entries.extend(cell.entries(v).filter(|&i| !source[cell.adj[i] as usize]).map(|i| i as u32));
        }
    }
    let a = source.iter().filter(|&&s| s).count();
    let (cover, cost) = match places {
        Places::States(_, Lift::Stretch) => (Vec::new(), entries.len() as u64),
        Places::States(u, Lift::Junction) => lightest_cover(cell, &entries, |v| arriving(u, v)),
        Places::Junctions => lightest_cover(cell, &entries, |_| 1),
    };
    Some(Cut {
        larger: a.max(cell.n() - a),
        source,
        entries,
        cover,
        cost,
    })
}

/// Dinic's maximum flow from the sources to the sinks, a unit of capacity
/// each way along every stretch; returns the junctions still reachable from
/// the sources when it's done (the minimum cut's sources' side), or `None` if
/// pushed flow strictly exceeds `limit`.
fn source_side(cell: &Cell, role: &[u8], limit: Option<&AtomicU64>) -> Option<Vec<bool>> {
    let n = cell.n();
    debug_assert_eq!(role.len(), n);
    let mut sources_count = 0usize;
    let mut boundary_sources: Vec<u32> = Vec::new();
    for v in 0..n {
        if role[v] == SOURCE {
            sources_count += 1;
            if cell.entries(v).any(|i| role[cell.adj[i] as usize] != SOURCE) {
                boundary_sources.push(v as u32);
            }
        }
    }
    if boundary_sources.is_empty() {
        return Some(role.iter().map(|&r| r == SOURCE).collect());
    }
    let interior_sources = sources_count - boundary_sources.len();
    let mut flow = vec![0i8; cell.adj.len()];
    let mut level = vec![NONE; n];
    let mut next = vec![0u32; n];
    let mut queue: Vec<u32> = Vec::with_capacity(n - interior_sources);
    let mut path: Vec<u32> = Vec::new();
    let mut pushed = 0u64;
    loop {
        if limit.is_some_and(|l| pushed > l.load(Ordering::Relaxed)) {
            return None;
        }
        // Levels by breadth-first search over what can still carry flow.
        // Mark every SOURCE at level 0 so interior sources stay reachable in
        // the final cut and never accept incoming relaxations; only boundary
        // sources can reach non-SOURCE vertices.
        for (l, &r) in level.iter_mut().zip(role) {
            *l = if r == SOURCE { 0 } else { NONE };
        }
        queue.clear();
        queue.extend_from_slice(&boundary_sources);
        let mut sink = NONE;
        let mut at = 0;
        while at < queue.len() {
            let v = queue[at] as usize;
            at += 1;
            if level[v] >= sink {
                break;
            }
            for i in cell.entries(v) {
                let w = cell.adj[i] as usize;
                if flow[i] < 1 && level[w] == NONE {
                    level[w] = level[v] + 1;
                    if role[w] == SINK {
                        sink = sink.min(level[w]);
                    }
                    queue.push(w as u32);
                }
            }
        }
        if sink == NONE {
            return Some(level.iter().map(|&l| l != NONE).collect());
        }
        // A blocking flow along the levels, by depth-first search. Interior
        // sources have only level-0 neighbours, so they have no outgoing
        // level-1 edges and cannot participate in DFS.
        next.copy_from_slice(&cell.first[..n]);
        for &s in &boundary_sources {
            let mut v = s as usize;
            path.clear();
            loop {
                if role[v] == SINK {
                    for &i in &path {
                        flow[i as usize] += 1;
                        flow[cell.twin[i as usize] as usize] -= 1;
                    }
                    pushed += 1;
                    if limit.is_some_and(|l| pushed > l.load(Ordering::Relaxed)) {
                        return None;
                    }
                    path.clear();
                    v = s as usize;
                    continue;
                }
                let end = cell.first[v + 1];
                let mut onward = false;
                while next[v] < end {
                    let i = next[v] as usize;
                    let w = cell.adj[i] as usize;
                    if flow[i] < 1 && level[w] == level[v] + 1 && level[w] <= sink {
                        path.push(i as u32);
                        v = w;
                        onward = true;
                        break;
                    }
                    next[v] += 1;
                }
                if !onward {
                    // A dead end for the rest of this phase.
                    level[v] = NONE;
                    match path.pop() {
                        None => break,
                        Some(i) => {
                            v = cell.adj[cell.twin[i as usize] as usize] as usize;
                            next[v] += 1;
                        }
                    }
                }
            }
        }
    }
}

/// States arriving at a junction: what lifting it costs.
fn arriving(u: &Union, v: u32) -> u64 {
    u.out_arcs(v).iter().map(|&a| 1 + u.clones_of(a ^ 1).count() as u64).sum()
}

/// The lightest junctions that touch every cut stretch, each weighing
/// `weight(its global id)`: a minimum weight vertex cover of the cut, by
/// König (a maximum flow from the sources' ends to the sinks' ends, each
/// end's capacity its weight). Returns the junctions (local ids) and their
/// weight.
fn lightest_cover(cell: &Cell, entries: &[u32], weight: impl Fn(u32) -> u64) -> (Vec<u32>, u64) {
    // The entry's own junction is on the sources' side.
    let mut owner = Vec::with_capacity(entries.len());
    for &i in entries {
        let v = cell.first.partition_point(|&f| f <= i) - 1;
        owner.push(v as u32);
    }
    let mut ends_a: Vec<u32> = owner.clone();
    ends_a.sort_unstable();
    ends_a.dedup();
    let mut ends_b: Vec<u32> = entries.iter().map(|&i| cell.adj[i as usize]).collect();
    ends_b.sort_unstable();
    ends_b.dedup();
    // Nodes: 0 the source, 1 the sink, then the a ends, then the b ends.
    let (na, nb) = (ends_a.len(), ends_b.len());
    let mut net = Net::new(2 + na + nb);
    for (k, &v) in ends_a.iter().enumerate() {
        net.arc(0, 2 + k, weight(cell.ids[v as usize]));
    }
    for (k, &v) in ends_b.iter().enumerate() {
        net.arc(2 + na + k, 1, weight(cell.ids[v as usize]));
    }
    let mut pairs: Vec<(usize, usize)> = entries
        .iter()
        .zip(&owner)
        .map(|(&i, &v)| {
            let a = ends_a.binary_search(&v).unwrap();
            let b = ends_b.binary_search(&cell.adj[i as usize]).unwrap();
            (a, b)
        })
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    for (a, b) in pairs {
        net.arc(2 + a, 2 + na + b, u64::MAX / 4);
    }
    let (cost, reached) = net.max_flow(0, 1);
    let mut cover: Vec<u32> = ends_a.iter().enumerate().filter(|&(k, _)| !reached[2 + k]).map(|(_, &v)| v).collect();
    cover.extend(ends_b.iter().enumerate().filter(|&(k, _)| reached[2 + na + k]).map(|(_, &v)| v));
    (cover, cost)
}

/// A small flow network for the cover: arcs in pairs, `a ^ 1` the reverse.
struct Net {
    out: Vec<Vec<usize>>,
    to: Vec<usize>,
    cap: Vec<u64>,
}

impl Net {
    fn new(n: usize) -> Net {
        Net {
            out: vec![Vec::new(); n],
            to: Vec::new(),
            cap: Vec::new(),
        }
    }
    fn arc(&mut self, a: usize, b: usize, cap: u64) {
        self.out[a].push(self.to.len());
        self.to.push(b);
        self.cap.push(cap);
        self.out[b].push(self.to.len());
        self.to.push(a);
        self.cap.push(0);
    }
    /// Edmonds and Karp; returns the flow and what the source still reaches.
    fn max_flow(&mut self, s: usize, t: usize) -> (u64, Vec<bool>) {
        let n = self.out.len();
        let mut total = 0;
        loop {
            let mut via = vec![usize::MAX; n];
            let mut seen = vec![false; n];
            seen[s] = true;
            let mut queue = std::collections::VecDeque::from([s]);
            while let Some(v) = queue.pop_front() {
                for &a in &self.out[v] {
                    let w = self.to[a];
                    if self.cap[a] > 0 && !seen[w] {
                        seen[w] = true;
                        via[w] = a;
                        queue.push_back(w);
                    }
                }
            }
            if !seen[t] {
                return (total, seen);
            }
            let mut push = u64::MAX;
            let mut v = t;
            while v != s {
                push = push.min(self.cap[via[v]]);
                v = self.to[via[v] ^ 1];
            }
            let mut v = t;
            while v != s {
                self.cap[via[v]] -= push;
                self.cap[via[v] ^ 1] += push;
                v = self.to[via[v] ^ 1];
            }
            total += push;
        }
    }
}

/// A leaf cell's places, by minimum degree: the group (a junction, a
/// junction's arrivals, or a direction and its clones) whose places have
/// the fewest neighbours left is contracted next, its neighbours joined,
/// until none is left. Neighbours outside the cell count; they're all
/// ranked above it.
fn leaf(j: &Junctions, places: Places, cell: &Cell, p: &OrderParams) -> Vec<u32> {
    let u = match places {
        Places::Junctions => return junction_min_degree(j, cell),
        Places::States(u, _) => u,
    };
    let mut states = Vec::new();
    let mut groups: Vec<Range<usize>> = Vec::new();
    match p.lift {
        Lift::Junction => {
            for &v in &cell.ids {
                let s = states.len();
                u.arrivals(v, &mut states);
                if states.len() > s {
                    groups.push(s..states.len());
                }
            }
        }
        Lift::Stretch => {
            // Each direction with its clones after it.
            for v in 0..cell.n() {
                for i in cell.entries(v) {
                    if cell.de[i] & 1 == 0 {
                        for de in [cell.de[i], cell.de[i] + 1] {
                            let s = states.len();
                            states.push(de);
                            states.extend(u.clones_of(de));
                            groups.push(s..states.len());
                        }
                    }
                }
            }
        }
    }
    if states.len() <= 1 {
        return states;
    }
    min_degree(u, cell, &states, &groups)
}

/// A leaf cell's junctions by minimum degree, each its own group.
fn junction_min_degree(j: &Junctions, cell: &Cell) -> Vec<u32> {
    let k = cell.n();
    if k <= 1 {
        return cell.ids.clone();
    }
    // Neighbours outside the cell, by global id (a cell's ids ascend).
    let mut outside: Vec<u32> = cell
        .ids
        .iter()
        .flat_map(|&v| j.out_arcs(v).iter().map(|&a| j.head(a)))
        .filter(|w| cell.ids.binary_search(w).is_err())
        .collect();
    outside.sort_unstable();
    outside.dedup();
    let mut pairs = Vec::new();
    for (a, &v) in cell.ids.iter().enumerate() {
        for &arc in j.out_arcs(v) {
            let w = j.head(arc);
            let b = match cell.ids.binary_search(&w) {
                Ok(b) => b as u32,
                Err(_) => (k + outside.binary_search(&w).unwrap()) as u32,
            };
            if b != a as u32 {
                pairs.push((a as u32, b));
            }
        }
    }
    let groups: Vec<Range<usize>> = (0..k).map(|i| i..i + 1).collect();
    eliminate(k, outside.len(), &pairs, &groups, &cell.ids)
}

fn min_degree(u: &Union, cell: &Cell, states: &[u32], groups: &[Range<usize>]) -> Vec<u32> {
    let k = states.len();
    let mut sorted: Vec<(u32, u32)> = states.iter().enumerate().map(|(i, &x)| (x, i as u32)).collect();
    sorted.sort_unstable();
    let inside = |x: u32| sorted.binary_search_by_key(&x, |e| e.0).ok().map(|j| sorted[j].1);
    // Every transition touching a leaf state leaves a junction of the cell
    // or one next to it: the states arriving there are all it can come from.
    let mut junctions: Vec<u32> = cell.ids.clone();
    for &v in &cell.ids {
        junctions.extend(u.out_arcs(v).iter().map(|&a| u.head(a)));
    }
    junctions.sort_unstable();
    junctions.dedup();
    let mut from = Vec::new();
    for v in junctions {
        u.arrivals(v, &mut from);
    }
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let mut outside: Vec<u32> = Vec::new();
    for &z in &from {
        let lz = inside(z);
        for &y in u.successors(z) {
            if y == z {
                continue;
            }
            let ly = inside(y);
            match (lz, ly) {
                (None, None) => continue,
                (Some(_), None) => outside.push(y),
                (None, Some(_)) => outside.push(z),
                _ => {}
            }
            pairs.push((z, y));
        }
    }
    outside.sort_unstable();
    outside.dedup();
    let id = |x: u32| inside(x).unwrap_or_else(|| k as u32 + outside.binary_search(&x).unwrap() as u32);
    let local: Vec<(u32, u32)> = pairs.into_iter().map(|(z, y)| (id(z), id(y))).collect();
    eliminate(k, outside.len(), &local, groups, states)
}

/// Minimum degree elimination of `k` places with `outside` neighbours
/// beyond them (ids `k..`), given each arc as a pair of ids (either way
/// round): the places, `items[i]` for id `i`, a group at a time.
fn eliminate(k: usize, outside: usize, pairs: &[(u32, u32)], groups: &[Range<usize>], items: &[u32]) -> Vec<u32> {
    let words = (k + outside).div_ceil(64);
    let mut adj = vec![0u64; k * words];
    let set = |adj: &mut [u64], row: u32, col: u32| adj[row as usize * words + col as usize / 64] |= 1 << (col % 64);
    for &(a, b) in pairs {
        if (a as usize) < k {
            set(&mut adj, a, b);
        }
        if (b as usize) < k {
            set(&mut adj, b, a);
        }
    }
    let mut group_of = vec![0usize; k];
    for (g, r) in groups.iter().enumerate() {
        for i in r.clone() {
            group_of[i] = g;
        }
    }
    let mut row = vec![0u64; words];
    let score = |adj: &[u64], row: &mut [u64], g: usize| -> u32 {
        row.fill(0);
        for x in groups[g].clone() {
            for (r, a) in row.iter_mut().zip(&adj[x * words..(x + 1) * words]) {
                *r |= a;
            }
        }
        for x in groups[g].clone() {
            row[x / 64] &= !(1 << (x % 64));
        }
        row.iter().map(|w| w.count_ones()).sum()
    };
    let mut scores: Vec<u32> = (0..groups.len()).map(|g| score(&adj, &mut row, g)).collect();
    let mut done = vec![false; groups.len()];
    let mut out = Vec::with_capacity(k);
    let mut touched = Vec::new();
    for _ in 0..groups.len() {
        let g = (0..groups.len()).filter(|&g| !done[g]).min_by_key(|&g| (scores[g], g)).unwrap();
        done[g] = true;
        for x in groups[g].clone() {
            row.copy_from_slice(&adj[x * words..(x + 1) * words]);
            row[x / 64] &= !(1 << (x % 64));
            for (w, &bits) in row.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let y = w * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if y >= k {
                        break;
                    }
                    let r = &mut adj[y * words..(y + 1) * words];
                    for (a, b) in r.iter_mut().zip(&row) {
                        *a |= b;
                    }
                    r[y / 64] &= !(1 << (y % 64));
                    r[x / 64] &= !(1 << (x % 64));
                    touched.push(group_of[y]);
                }
            }
            adj[x * words..(x + 1) * words].fill(0);
            out.push(items[x]);
        }
        touched.sort_unstable();
        touched.dedup();
        for &t in &touched {
            if !done[t] {
                scores[t] = score(&adj, &mut row, t);
            }
        }
        touched.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::JunctionEdges;
    use super::*;

    fn reference_sort_roles(key: &[f64], q: usize) -> Vec<u8> {
        let n = key.len();
        let mut by: Vec<u32> = (0..n as u32).collect();
        by.sort_unstable_by(|&x, &y| key[x as usize].total_cmp(&key[y as usize]).then(x.cmp(&y)));
        let mut role = vec![0u8; n];
        let q = q.min(n);
        for &v in &by[..q] {
            role[v as usize] = SOURCE;
        }
        for &v in &by[n - q..] {
            role[v as usize] = SINK;
        }
        role
    }

    fn reference_source_side(cell: &Cell, role: &[u8]) -> Vec<bool> {
        let n = cell.n();
        let mut flow = vec![0i8; cell.adj.len()];
        let mut level = vec![NONE; n];
        let mut next = vec![0u32; n];
        let mut queue: Vec<u32> = Vec::with_capacity(n);
        let sources: Vec<u32> = (0..n as u32).filter(|&v| role[v as usize] == SOURCE).collect();
        let mut path: Vec<u32> = Vec::new();
        loop {
            level.fill(NONE);
            queue.clear();
            for &s in &sources {
                level[s as usize] = 0;
                queue.push(s);
            }
            let mut sink = NONE;
            let mut at = 0;
            while at < queue.len() {
                let v = queue[at] as usize;
                at += 1;
                if level[v] >= sink {
                    break;
                }
                for i in cell.entries(v) {
                    let w = cell.adj[i] as usize;
                    if flow[i] < 1 && level[w] == NONE {
                        level[w] = level[v] + 1;
                        if role[w] == SINK {
                            sink = sink.min(level[w]);
                        }
                        queue.push(w as u32);
                    }
                }
            }
            if sink == NONE {
                return level.iter().map(|&l| l != NONE).collect();
            }
            next.copy_from_slice(&cell.first[..n]);
            for &s in &sources {
                let mut v = s as usize;
                path.clear();
                loop {
                    if role[v] == SINK {
                        for &i in &path {
                            flow[i as usize] += 1;
                            flow[cell.twin[i as usize] as usize] -= 1;
                        }
                        path.clear();
                        v = s as usize;
                        continue;
                    }
                    let end = cell.first[v + 1];
                    let mut onward = false;
                    while next[v] < end {
                        let i = next[v] as usize;
                        let w = cell.adj[i] as usize;
                        if flow[i] < 1 && level[w] == level[v] + 1 && level[w] <= sink {
                            path.push(i as u32);
                            v = w;
                            onward = true;
                            break;
                        }
                        next[v] += 1;
                    }
                    if !onward {
                        level[v] = NONE;
                        match path.pop() {
                            None => break,
                            Some(i) => {
                                v = cell.adj[cell.twin[i as usize] as usize] as usize;
                                next[v] += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    fn build_graph(coords: &[[i32; 2]], edges: &[(u32, u32)]) -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>) {
        let n = coords.len();
        let edge_from: Vec<u32> = edges.iter().map(|&(a, _)| a).collect();
        let edge_to: Vec<u32> = edges.iter().map(|&(_, b)| b).collect();
        let mut lists = vec![Vec::new(); n];
        for (e, &(a, b)) in edges.iter().enumerate() {
            lists[a as usize].push((e as u32) * 2);
            lists[b as usize].push((e as u32) * 2 + 1);
        }
        let mut first_out = Vec::with_capacity(n + 1);
        let mut arc_de = Vec::with_capacity(edges.len() * 2);
        first_out.push(0u32);
        for l in lists {
            arc_de.extend(l);
            first_out.push(arc_de.len() as u32);
        }
        (first_out, arc_de, edge_from, edge_to)
    }

    fn grid_graph(w: usize, h: usize) -> (Vec<[i32; 2]>, Vec<(u32, u32)>) {
        let mut coords = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                coords.push([(x as i32) * 1000, (y as i32) * 1000]);
            }
        }
        let mut edges = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let v = (y * w + x) as u32;
                if x + 1 < w {
                    edges.push((v, v + 1));
                }
                if y + 1 < h {
                    edges.push((v, v + w as u32));
                }
            }
        }
        (coords, edges)
    }

    #[test]
    fn partition_roles_matches_full_sort_across_edge_cases() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        // Exhaustive small sizes n = 0..=20 and every q in 0..=n+1.
        for n in 0..=20 {
            let distinct: Vec<f64> = (0..n).map(|i| ((i * 7 + 3) % n.max(1)) as f64 - 5.0).collect();
            let all_equal = vec![1.5f64; n];
            let signed_zero: Vec<f64> = (0..n).map(|i| if i % 2 == 0 { -0.0 } else { 0.0 }).collect();
            let ties: Vec<f64> = (0..n).map(|_| (next_u64() % 4) as f64 - 1.0).collect();
            for key in [&distinct, &all_equal, &signed_zero, &ties] {
                for q in 0..=n + 1 {
                    let got = partition_roles(key, q);
                    let want = reference_sort_roles(key, q);
                    assert_eq!(got, want, "mismatch for n={n} q={q} key={key:?}");
                }
            }
        }

        // Larger sizes with ties and duplicates.
        for n in [64usize, 127, 256, 513] {
            let key: Vec<f64> = (0..n).map(|_| (next_u64() % 37) as f64 * 0.25 - 4.0).collect();
            for q in [0, 1, 2, n / 4, n / 2, n / 2 + 1, n - 1, n] {
                assert_eq!(partition_roles(&key, q), reference_sort_roles(&key, q), "n={n} q={q}");
            }
        }
    }

    #[test]
    fn source_side_matches_all_sources_reference() {
        // 1. 2D grids of multiple shapes and balance shares.
        for (w, h) in [(5, 5), (12, 8), (16, 16)] {
            let (coords, edges) = grid_graph(w, h);
            let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
            let j = Junctions {
                coord: &coords,
                first_out: &first_out,
                arc_de: &arc_de,
                edges: JunctionEdges::V4 {
                    from: &edge_from,
                    to: &edge_to,
                },
            };
            let cell = Cell::whole(&j);
            let n = cell.n();
            for dir in [[1.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, -1.0]] {
                let key: Vec<f64> = coords.iter().map(|c| f64::from(c[0]) * dir[0] + f64::from(c[1]) * dir[1]).collect();
                for q in [1, n / 4, n / 2] {
                    let role = partition_roles(&key, q);
                    assert_eq!(
                        source_side(&cell, &role, None).unwrap(),
                        reference_source_side(&cell, &role),
                        "grid {w}x{h} q={q}"
                    );
                }
            }
        }

        // 2. Disconnected components, isolated nodes, parallel edges, and self-loops.
        let coords = vec![[0, 0]; 12];
        let edges = vec![
            (0, 1),
            (1, 2),
            (2, 3),
            (0, 1), // parallel edge
            (0, 0), // self-loop on source
            (4, 5),
            (5, 6), // second component
            (7, 8), // third component
            (9, 10),
        ]; // node 11 isolated
        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let cell = Cell::whole(&j);
        let roles = [
            vec![0u8; 12],    // no sources or sinks
            vec![SOURCE; 12], // all sources (all interior)
            vec![SINK; 12],   // all sinks
            vec![SOURCE, SOURCE, 0, SINK, SOURCE, SOURCE, SOURCE, 0, SINK, SOURCE, SINK, SOURCE],
            vec![SOURCE, SOURCE, SOURCE, 0, 0, 0, 0, 0, 0, 0, 0, 0], // sources with no sinks
        ];
        for (idx, role) in roles.iter().enumerate() {
            assert_eq!(source_side(&cell, role, None).unwrap(), reference_source_side(&cell, role), "edge case {idx}");
        }
    }

    #[test]
    fn best_cut_and_order_are_bit_identical_to_reference() {
        // Two grids bridged by a few edges plus a disconnected component.
        let (mut coords, mut edges) = grid_graph(12, 10);
        let base = coords.len() as u32;
        let (coords2, edges2) = grid_graph(8, 8);
        for c in coords2 {
            coords.push([c[0] + 15_000, c[1] + 2_000]);
        }
        for (a, b) in edges2 {
            edges.push((a + base, b + base));
        }
        // Bridge edges between the two grids.
        edges.push((11, base));
        edges.push((11 + 12 * 4, base + 8 * 4));
        // Add a disconnected 4x4 island.
        let base3 = coords.len() as u32;
        let (coords3, edges3) = grid_graph(4, 4);
        for c in coords3 {
            coords.push([c[0] + 40_000, c[1]]);
        }
        for (a, b) in edges3 {
            edges.push((a + base3, b + base3));
        }

        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let p = OrderParams {
            leaf: 8,
            balance: 0.25,
            ..OrderParams::default()
        };

        // Compare `best_cut` on the main connected component against reference sort + all-source Dinic.
        let cell = Cell::whole(&j);
        let (comp, count) = cell.components();
        assert_eq!(count, 2);
        let main_cell = cell.split(&comp, count).into_iter().next().unwrap();
        let got_cut = best_cut(&j, Places::Junctions, &main_cell, &p);

        let n = main_cell.n();
        let lat = main_cell.ids.iter().map(|&v| f64::from(j.coord[v as usize][1])).sum::<f64>() / n as f64 * 1e-7;
        let k = lat.to_radians().cos();
        let xy: Vec<[f64; 2]> = main_cell
            .ids
            .iter()
            .map(|&v| {
                let c = j.coord[v as usize];
                [f64::from(c[0]) * k, f64::from(c[1])]
            })
            .collect();
        let d = std::f64::consts::FRAC_1_SQRT_2;
        let directions = [[1.0, 0.0], [0.0, 1.0], [d, d], [d, -d]];
        let q = ((n as f64 * p.balance) as usize).max(1);
        let want_cut = directions
            .iter()
            .map(|&[a, b]| {
                let key: Vec<f64> = xy.iter().map(|c| c[0] * a + c[1] * b).collect();
                let role = reference_sort_roles(&key, q);
                let source = reference_source_side(&main_cell, &role);
                let mut entries = Vec::new();
                for v in 0..main_cell.n() {
                    if source[v] {
                        entries.extend(main_cell.entries(v).filter(|&i| !source[main_cell.adj[i] as usize]).map(|i| i as u32));
                    }
                }
                let sa = source.iter().filter(|&&s| s).count();
                let (cover, cost) = lightest_cover(&main_cell, &entries, |_| 1);
                Cut {
                    larger: sa.max(main_cell.n() - sa),
                    source,
                    entries,
                    cover,
                    cost,
                }
            })
            .min_by_key(|c| (c.cost, c.larger))
            .unwrap();

        assert_eq!(got_cut.cost, want_cut.cost);
        assert_eq!(got_cut.larger, want_cut.larger);
        assert_eq!(got_cut.source, want_cut.source);
        assert_eq!(got_cut.entries, want_cut.entries);
        assert_eq!(got_cut.cover, want_cut.cover);

        // Full order is a valid permutation and deterministic across thread pools.
        let o1 = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| junction_order(&j, &p));
        let o4 = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap()
            .install(|| junction_order(&j, &p));
        assert_eq!(o1, o4);
        assert_eq!(o1.len(), coords.len());
        let mut sorted = o1;
        sorted.sort_unstable();
        assert_eq!(sorted, (0..coords.len() as u32).collect::<Vec<_>>());
    }

    fn reference_best_cut(j: &Junctions, places: Places, cell: &Cell, p: &OrderParams) -> Cut {
        let n = cell.n();
        let lat = cell.ids.iter().map(|&v| f64::from(j.coord[v as usize][1])).sum::<f64>() / n as f64 * 1e-7;
        let k = lat.to_radians().cos();
        let d = std::f64::consts::FRAC_1_SQRT_2;
        let directions = [[1.0, 0.0], [0.0, 1.0], [d, d], [d, -d]];
        let q = ((n as f64 * p.balance) as usize).max(1);
        directions
            .iter()
            .map(|&[a, b]| {
                let key: Vec<f64> = cell
                    .ids
                    .iter()
                    .map(|&v| {
                        let c = j.coord[v as usize];
                        (f64::from(c[0]) * k) * a + f64::from(c[1]) * b
                    })
                    .collect();
                let role = partition_roles(&key, q);
                cut_between(places, cell, &role, None).unwrap()
            })
            .min_by_key(|c| (c.cost, c.larger))
            .unwrap()
    }

    fn reference_dissect(j: &Junctions, places: Places, cell: Cell, p: &OrderParams) -> Vec<u32> {
        if cell.n() <= p.leaf {
            return leaf(j, places, &cell, p);
        }
        let (comp, count) = cell.components();
        if count > 1 {
            let pieces = cell.split(&comp, count);
            drop(cell);
            return pieces.into_iter().flat_map(|c| reference_dissect(j, places, c, p)).collect();
        }
        let cut = reference_best_cut(j, places, &cell, p);
        let mut separator = Vec::new();
        let part: Vec<u32> = match places {
            Places::States(u, Lift::Stretch) => {
                let mut stretches: Vec<u32> = cut.entries.iter().map(|&i| cell.de[i as usize] >> 1).collect();
                stretches.sort_unstable();
                for s in stretches {
                    u.stretch_states(s, &mut separator);
                }
                cut.source.iter().map(|&s| if s { 0 } else { 1 }).collect()
            }
            Places::States(_, Lift::Junction) | Places::Junctions => {
                let mut junctions: Vec<u32> = cut.cover.iter().map(|&v| cell.ids[v as usize]).collect();
                junctions.sort_unstable();
                match places {
                    Places::States(u, _) => {
                        for v in junctions {
                            u.arrivals(v, &mut separator);
                        }
                    }
                    Places::Junctions => separator = junctions,
                }
                let mut part: Vec<u32> = cut.source.iter().map(|&s| if s { 0 } else { 1 }).collect();
                for &v in &cut.cover {
                    part[v as usize] = NONE;
                }
                part
            }
        };
        let mut sides = cell.split(&part, 2);
        drop(cell);
        let (b, a) = (sides.pop().unwrap(), sides.pop().unwrap());
        let mut out = reference_dissect(j, places, a, p);
        out.extend(reference_dissect(j, places, b, p));
        out.extend(separator);
        out
    }

    #[test]
    fn order_params_default_leaf_is_256() {
        assert_eq!(OrderParams::default().leaf, 256);
    }

    #[test]
    fn source_side_aborts_strictly_above_limit_and_keeps_ties() {
        let (coords, edges) = grid_graph(60, 6);
        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let cell = Cell::whole(&j);
        let q = (cell.n() as f64 * 0.25) as usize;

        // Horizontal split has cut flow 60; vertical split has cut flow 6.
        let horiz_key: Vec<f64> = coords.iter().map(|c| f64::from(c[1])).collect();
        let horiz_role = partition_roles(&horiz_key, q);
        let exact_bound = AtomicU64::new(6);
        assert!(source_side(&cell, &horiz_role, Some(&exact_bound)).is_none());

        // Vertical split has cut flow == 6; strict `>` must keep it intact.
        let vert_key: Vec<f64> = coords.iter().map(|c| f64::from(c[0])).collect();
        let vert_role = partition_roles(&vert_key, q);
        let want = source_side(&cell, &vert_role, None).unwrap();
        let got = source_side(&cell, &vert_role, Some(&exact_bound)).unwrap();
        assert_eq!(got, want);
        // Limit 5 strictly below flow 6 must abort.
        let tight_bound = AtomicU64::new(5);
        assert!(source_side(&cell, &vert_role, Some(&tight_bound)).is_none());
    }

    #[test]
    fn best_cut_cutoff_matches_uncut_across_shapes_and_threads() {
        // Case 1: elongated grid where one axis cut is tiny and perpendicular is huge.
        let elongated = grid_graph(80, 6);
        // Case 2: high-degree hub where vertex cover cost (1) is far below edge cut flow.
        let mut hub_coords = vec![[0, 0]];
        let mut hub_edges = Vec::new();
        for i in 0..24u32 {
            let side = if i < 12 { -1000 } else { 1000 };
            hub_coords.push([side, ((i % 12) as i32 - 6) * 1000]);
            hub_edges.push((0, i + 1));
        }
        // Add a few cross edges on each side so cells stay connected.
        for i in 1..12u32 {
            hub_edges.push((i, i + 1));
        }
        for i in 13..24u32 {
            hub_edges.push((i, i + 1));
        }
        // Case 3: bridged grids + parallel edges + disconnected island.
        let (mut mixed_coords, mut mixed_edges) = grid_graph(14, 10);
        let base = mixed_coords.len() as u32;
        let (c2, e2) = grid_graph(10, 6);
        for c in c2 {
            mixed_coords.push([c[0] + 16_000, c[1]]);
        }
        for (a, b) in e2 {
            mixed_edges.push((a + base, b + base));
        }
        mixed_edges.push((13, base));
        mixed_edges.push((13, base)); // parallel bridge
        mixed_edges.push((0, 0)); // self-loop
        let p = OrderParams {
            leaf: 8,
            balance: 0.25,
            ..OrderParams::default()
        };

        for (name, (coords, edges)) in [
            ("elongated_80x6", elongated),
            ("hub_star", (hub_coords, hub_edges)),
            ("mixed_parallel", (mixed_coords, mixed_edges)),
        ] {
            let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
            let j = Junctions {
                coord: &coords,
                first_out: &first_out,
                arc_de: &arc_de,
                edges: JunctionEdges::V4 {
                    from: &edge_from,
                    to: &edge_to,
                },
            };
            let want_cut = reference_best_cut(&j, Places::Junctions, &Cell::whole(&j), &p);
            let want_order = reference_dissect(&j, Places::Junctions, Cell::whole(&j), &p);
            for threads in [1, 2, 4, 8] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let got_cut = pool.install(|| best_cut(&j, Places::Junctions, &Cell::whole(&j), &p));
                assert_eq!(got_cut.cost, want_cut.cost, "{name} t={threads}");
                assert_eq!(got_cut.larger, want_cut.larger, "{name} t={threads}");
                assert_eq!(got_cut.source, want_cut.source, "{name} t={threads}");
                assert_eq!(got_cut.entries, want_cut.entries, "{name} t={threads}");
                assert_eq!(got_cut.cover, want_cut.cover, "{name} t={threads}");

                let got_dissect = pool.install(|| dissect(&j, Places::Junctions, Cell::whole(&j), &p));
                assert_eq!(got_dissect, want_order, "{name} dissect mismatch t={threads}");
                let unit_weight = vec![1u32; coords.len()];
                let (got_blocks_order, got_block_lens) = pool.install(|| dissect_blocks(&j, Cell::whole(&j), &unit_weight, &p));
                assert_eq!(got_blocks_order, want_order, "{name} dissect_blocks mismatch t={threads}");
                assert_eq!(got_block_lens.iter().map(|&l| l as usize).sum::<usize>(), coords.len());
            }
            let folded_one = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap()
                .install(|| junction_order(&j, &p));
            for threads in [2, 4, 8] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let got = pool.install(|| junction_order(&j, &p));
                assert_eq!(got, folded_one, "{name} folded junction_order mismatch t={threads}");
            }
        }
    }

    #[test]
    fn state_order_cutoff_matches_uncut_for_both_lifts() {
        let mut net = crate::test_support::Network::new(&{
            let mut cs = Vec::new();
            for y in 0..4i32 {
                for x in 0..24i32 {
                    cs.push([x * 1000, y * 1000]);
                }
            }
            cs
        });
        for y in 0..4u32 {
            for x in 0..24u32 {
                let v = y * 24 + x;
                if x + 1 < 24 {
                    net.edge(v, v + 1);
                }
                if y + 1 < 4 {
                    net.edge(v, v + 24);
                }
            }
        }
        let g = net.build();
        let u = Union::from_graph(&g).unwrap();
        let j = u.junctions();
        for lift in [Lift::Stretch, Lift::Junction] {
            let p = OrderParams { lift, leaf: 8, balance: 0.25 };
            let want = reference_dissect(&j, Places::States(&u, lift), Cell::whole(&j), &p);
            for threads in [1, 2, 4, 8] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let got = pool.install(|| order(&u, &p));
                assert_eq!(got, want, "lift={lift:?} t={threads}");
            }
        }
    }

    /// Asserts that `order` is a valid permutation of `0..n`, produces a valid
    /// chordal hierarchy and `SupernodeTree`, and satisfies the exact dead-end
    /// (up-degree <= 1, zero fill) and chain (up-degree <= 2, below both core
    /// endpoints) invariants.
    fn assert_folded_order_invariants(name: &str, coords: &[[i32; 2]], edges: &[(u32, u32)], p: &OrderParams) -> (Vec<u32>, super::super::Hierarchy) {
        let n = coords.len();
        let (first_out, arc_de, edge_from, edge_to) = build_graph(coords, edges);
        let j = Junctions {
            coord: coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let folded = fold_junctions(&j);
        let ord = junction_order(&j, p);
        assert_eq!(ord.len(), n, "{name}: wrong order length");
        let mut sorted = ord.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..n as u32).collect::<Vec<_>>(), "{name}: not a permutation");

        let h = super::super::junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        h.validate(&down).unwrap_or_else(|e| panic!("{name}: invalid hierarchy: {e:#}"));
        let st = super::super::SupernodeTree::new(&h);
        assert_eq!(st.n_ranks(), n, "{name}: supernode tree rank count");
        assert_eq!(st.max_depth(), h.depth().0, "{name}: supernode depth");

        // Every peeled dead-end vertex has upward degree <= 1 (0 fill!) and
        // strictly precedes its peel parent.
        for &v in &folded.peel_order {
            let r = h.rank[v as usize];
            let up = h.up(r);
            assert!(up.len() <= 1, "{name}: peeled vertex {v} had up-degree {} > 1", up.len());
            let pp = folded.peel_parent[v as usize];
            if pp == NONE {
                assert!(up.is_empty(), "{name}: isolated root {v} should have 0 upward arcs");
            } else {
                assert!(r < h.rank[pp as usize], "{name}: peeled {v} ranked above peel parent {pp}");
                assert_eq!(up, &[h.rank[pp as usize]], "{name}: peeled {v} up arc must be its peel parent");
            }
        }

        // Every chain vertex has upward degree <= 2 and strictly precedes both
        // core endpoints of its chain.
        for (ci, &(u, w)) in folded.chain_ends.iter().enumerate() {
            let ru = h.rank[u as usize];
            let rw = h.rank[w as usize];
            let lo = folded.chain_first[ci] as usize;
            let hi = folded.chain_first[ci + 1] as usize;
            for &c in &folded.chain_nodes[lo..hi] {
                let rc = h.rank[c as usize];
                assert!(rc < ru && rc < rw, "{name}: chain vertex {c} ranked above core endpoint ({u}, {w})");
                assert!(h.up(rc).len() <= 2, "{name}: chain vertex {c} had up-degree {} > 2", h.up(rc).len());
            }
        }
        (ord, h)
    }

    #[test]
    fn fold_edge_cases_valid_permutations_and_invariants() {
        let p = OrderParams {
            leaf: 8,
            ..OrderParams::default()
        };

        // 1. Empty graph.
        assert_folded_order_invariants("empty", &[], &[], &p);

        // 2. Single node (plain and with self-loop).
        assert_folded_order_invariants("single", &[[0, 0]], &[], &p);
        assert_folded_order_invariants("single_self_loop", &[[0, 0]], &[(0, 0)], &p);

        // 3. Disconnected isolated nodes (some with self-loops).
        let (ord, _) = assert_folded_order_invariants("isolated_nodes", &[[0, 0]; 5], &[(1, 1), (3, 3), (3, 3)], &p);
        assert_eq!(ord, vec![0, 1, 2, 3, 4], "isolated nodes must stay in ascending ID order");

        // 4. Pure forest of trees (0 core vertices): star + path + binary tree.
        // Tree A: nodes {0, 1, 2, 3, 4} (star at 2); Tree B: nodes {5, 6, 7, 8} (path);
        // Tree C: nodes {9, 10} (single edge). Verify contiguous grouping in min-ID order.
        let forest_coords: Vec<[i32; 2]> = (0..11).map(|i| [i * 1000, 0]).collect();
        let forest_edges = vec![(0, 2), (1, 2), (3, 2), (4, 2), (5, 6), (6, 7), (7, 8), (9, 10)];
        let (ord, h) = assert_folded_order_invariants("pure_forest", &forest_coords, &forest_edges, &p);
        assert_eq!(h.n_arcs(), forest_edges.len(), "pure forest must have 0 fill");
        let mut c0 = ord[0..5].to_vec();
        c0.sort_unstable();
        assert_eq!(c0, vec![0, 1, 2, 3, 4]);
        let mut c1 = ord[5..9].to_vec();
        c1.sort_unstable();
        assert_eq!(c1, vec![5, 6, 7, 8]);
        let mut c2 = ord[9..11].to_vec();
        c2.sort_unstable();
        assert_eq!(c2, vec![9, 10]);

        // 5. Pure 2-cycle (two vertices connected by 2 parallel edges).
        let (_, h2) = assert_folded_order_invariants("pure_2_cycle", &[[0, 0], [1000, 0]], &[(0, 1), (0, 1)], &p);
        assert_eq!(h2.n_arcs(), 1);

        // 6. Pure rings of length 3, 4, 15, 64 -> O(log L) elimination-tree depth!
        for len in [3usize, 4, 15, 64] {
            let coords: Vec<[i32; 2]> = (0..len).map(|i| [i as i32 * 1000, 0]).collect();
            let edges: Vec<(u32, u32)> = (0..len as u32).map(|i| (i, (i + 1) % len as u32)).collect();
            let (_, h) = assert_folded_order_invariants(&format!("ring_{len}"), &coords, &edges, &p);
            let want_depth = (len - 1).ilog2() + 2;
            assert_eq!(h.depth().0, want_depth, "ring_{len} depth must be O(log L)");
        }

        // 7. Multiple disconnected rings + pure ring with hanging deep dead-end trees.
        let mut coords: Vec<[i32; 2]> = (0..16).map(|i| [i * 1000, 0]).collect();
        let mut edges = vec![
            (0, 1),
            (1, 2),
            (2, 3),
            (3, 0), // ring 1
            (4, 5),
            (5, 6),
            (6, 7),
            (7, 8),
            (8, 4), // ring 2
        ];
        // Hanging dead-end chains of depth 3 attached to ring 1 and ring 2.
        edges.extend([(1, 9), (9, 10), (10, 11), (6, 12), (12, 13), (0, 14), (14, 15)]);
        assert_folded_order_invariants("rings_with_dead_ends", &coords, &edges, &p);

        // 8. Lollipop graph (deep tail attached to cycle) and figure-8 (two loops on one core vertex).
        let mut lollipop_edges = vec![(0, 1), (1, 2), (2, 3), (3, 0)];
        for i in 4..20u32 {
            lollipop_edges.push((if i == 4 { 0 } else { i - 1 }, i));
        }
        let lollipop_coords: Vec<[i32; 2]> = (0..20).map(|i| [i * 1000, 0]).collect();
        assert_folded_order_invariants("lollipop", &lollipop_coords, &lollipop_edges, &p);

        let fig8_coords: Vec<[i32; 2]> = (0..9).map(|i| [i * 1000, 0]).collect();
        let fig8_edges = vec![
            (0, 1),
            (1, 2),
            (2, 3),
            (3, 0),
            (0, 4),
            (4, 5),
            (5, 6),
            (6, 0),
            (2, 7),
            (7, 8),
            (0, 0), // self-loop on core hub
        ];
        assert_folded_order_invariants("figure_8", &fig8_coords, &fig8_edges, &p);

        // 9. Deep dead-end tree (depth 50) attached to the interior of a degree-2 chain
        // between two K4 core cliques, plus self-loops and parallel dead-ends.
        coords.clear();
        edges.clear();
        // Clique A: 0..4, Clique B: 4..8.
        for i in 0..8u32 {
            coords.push([(i as i32) * 1000, (i as i32 % 4) * 1000]);
        }
        for base in [0u32, 4] {
            for a in 0..4 {
                for b in (a + 1)..4 {
                    edges.push((base + a, base + b));
                }
            }
        }
        // Degree-2 chain 3 - 8 - 9 - 10 - 11 - 4.
        for i in 8..12u32 {
            coords.push([(i as i32) * 1000, 5000]);
        }
        edges.extend([(3, 8), (8, 9), (9, 10), (10, 11), (11, 4), (9, 9)]);
        // Deep dead-end path of length 50 hanging off chain interior vertex 10,
        // plus a parallel-edge dead end hanging off 10 and off core vertex 0.
        let mut prev = 10u32;
        for step in 0..50 {
            let v = coords.len() as u32;
            coords.push([10_000, 6000 + step * 200]);
            edges.push((prev, v));
            prev = v;
        }
        let pd1 = coords.len() as u32;
        coords.push([10_500, 5500]);
        edges.extend([(10, pd1), (10, pd1)]); // parallel dead-end on chain vertex
        let pd2 = coords.len() as u32;
        coords.push([500, -500]);
        edges.extend([(0, pd2), (0, pd2), (pd2, pd2)]); // parallel dead-end + self-loop on core vertex
        assert_folded_order_invariants("deep_dead_end_on_chain", &coords, &edges, &p);

        // 10. Dense grid (20x20) with hanging dead-end trees, split chains, parallel edges,
        // isolated trees, and isolated rings.
        let (mut gc, mut ge) = grid_graph(20, 20);
        // Split every 5th grid edge into a 3-node chain.
        let orig_len = ge.len();
        for idx in (0..orig_len).step_by(5) {
            let (a, b) = ge[idx];
            let pa = gc[a as usize];
            let pb = gc[b as usize];
            let m1 = gc.len() as u32;
            gc.push([(pa[0] * 2 + pb[0]) / 3, (pa[1] * 2 + pb[1]) / 3]);
            let m2 = gc.len() as u32;
            gc.push([(pa[0] + pb[0] * 2) / 3, (pa[1] + pb[1] * 2) / 3]);
            ge[idx] = (a, m1);
            ge.push((m1, m2));
            ge.push((m2, b));
        }
        // Add hanging dead-end trees of depth 1..3 across the grid.
        for v in (0..400u32).step_by(3) {
            let p0 = gc[v as usize];
            let d1 = gc.len() as u32;
            gc.push([p0[0] + 150, p0[1] + 250]);
            ge.push((v, d1));
            if v % 2 == 0 {
                let d2 = gc.len() as u32;
                gc.push([p0[0] + 300, p0[1] + 500]);
                ge.push((d1, d2));
                if v % 4 == 0 {
                    let d3 = gc.len() as u32;
                    gc.push([p0[0] + 450, p0[1] + 250]);
                    ge.push((d1, d3));
                }
            }
        }
        // Add a parallel edge, a self-loop, an isolated tree, and an isolated ring.
        ge.push((0, 1));
        ge.push((42, 42));
        let iso_base = gc.len() as u32;
        for k in 0..4i32 {
            gc.push([100_000 + k * 500, 0]);
        }
        ge.extend([(iso_base, iso_base + 1), (iso_base + 1, iso_base + 2), (iso_base + 1, iso_base + 3)]);
        let ring_base = gc.len() as u32;
        for k in 0..5i32 {
            gc.push([120_000 + k * 500, 0]);
        }
        ge.extend([
            (ring_base, ring_base + 1),
            (ring_base + 1, ring_base + 2),
            (ring_base + 2, ring_base + 3),
            (ring_base + 3, ring_base + 4),
            (ring_base + 4, ring_base),
        ]);
        assert_folded_order_invariants("dense_grid_mixed", &gc, &ge, &p);
    }

    #[test]
    fn fold_parallel_edges_and_chains_preserve_exact_capacities() {
        // Two K4 cliques: A = {0, 1, 2, 3}, B = {4, 5, 6, 7}.
        // Between core 3 and core 4:
        // - Chain 1: 3 ==(2)== 8 --(1)-- 4 -> unique deg(8) == 2, min capacity = min(2, 1) = 1.
        // - Chain 2: 3 ==(2)== 9 ==(3)== 4 -> unique deg(9) == 2, min capacity = min(2, 3) = 2.
        // - Parallel dead end on core 0: 0 ==(2)== 10 -> unique deg(10) == 1, peeled with 0 fill.
        // - Direct parallel edges between core 2 and core 5: 2 ==(2)== 5 -> capacity 2.
        let coords: Vec<[i32; 2]> = (0..11).map(|i| [i * 1000, 0]).collect();
        let mut edges = Vec::new();
        for base in [0u32, 4] {
            for a in 0..4 {
                for b in (a + 1)..4 {
                    edges.push((base + a, base + b));
                }
            }
        }
        // Chain 1 (cap 1): 3==8--4
        edges.extend([(3, 8), (3, 8), (8, 4)]);
        // Chain 2 (cap 2): 3==9===4
        edges.extend([(3, 9), (3, 9), (9, 4), (9, 4), (9, 4)]);
        // Parallel dead-end 10 attached to 0
        edges.extend([(0, 10), (0, 10)]);
        // Direct parallel edges 2==5
        edges.extend([(2, 5), (2, 5)]);

        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let folded = fold_junctions(&j);
        assert!(folded.peel_order.contains(&10), "parallel dead-end 10 must peel");
        assert_eq!(folded.peel_parent[10], 0);
        assert!(folded.chain_nodes.contains(&8), "vertex 8 (2 parallel + 1 single) must be a chain vertex");
        assert!(folded.chain_nodes.contains(&9), "vertex 9 (2 parallel + 3 parallel) must be a chain vertex");
        assert_eq!(folded.core_to_orig, vec![0, 1, 2, 3, 4, 5, 6, 7]);

        // Verify exact core-edge capacities between (3, 4) and (2, 5).
        let cap_3_4: u32 = folded
            .core_edges
            .iter()
            .filter(|&&(u, w, _)| (u == 3 && w == 4) || (u == 4 && w == 3))
            .map(|&(_, _, c)| c)
            .sum();
        assert_eq!(cap_3_4, 3, "two parallel chains (cap 1 + cap 2) must yield total capacity 3");
        let count_3_4 = folded.core_edges.iter().filter(|&&(u, w, _)| (u == 3 && w == 4) || (u == 4 && w == 3)).count();
        assert_eq!(count_3_4, 2, "two distinct chains must emit two core edge entries");

        let cap_2_5: u32 = folded
            .core_edges
            .iter()
            .filter(|&&(u, w, _)| (u == 2 && w == 5) || (u == 5 && w == 2))
            .map(|&(_, _, c)| c)
            .sum();
        assert_eq!(cap_2_5, 2, "direct parallel edges must keep capacity 2");

        // Also verify Dinic flow across the reduced core between A and B equals 3 + 2 = 5!
        let n_core = folded.core_to_orig.len();
        let mut core_edges_expanded = Vec::new();
        for &(u, w, cap) in &folded.core_edges {
            let cu = folded.orig_to_core[u as usize];
            let cw = folded.orig_to_core[w as usize];
            for _ in 0..cap {
                core_edges_expanded.push((cu, cw));
            }
        }
        let core_coords = vec![[0, 0]; n_core];
        let (cf, ca, cef, cet) = build_graph(&core_coords, &core_edges_expanded);
        let core_j = Junctions {
            coord: &core_coords,
            first_out: &cf,
            arc_de: &ca,
            edges: JunctionEdges::V4 { from: &cef, to: &cet },
        };
        let core_cell = Cell::whole(&core_j);
        let role = vec![SOURCE, SOURCE, SOURCE, SOURCE, SINK, SINK, SINK, SINK];
        let cut = cut_between(Places::Junctions, &core_cell, &role, None).unwrap();
        assert_eq!(cut.entries.len(), 5, "Dinic min-cut must see full capacity 5 across parallel chains + edges");

        assert_folded_order_invariants(
            "parallel_chains",
            &coords,
            &edges,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
    }

    /// Computes `SWTTCH02` hybrid cold-tail metrics for `h` at `hot_min`:
    /// `(hot_count, cold_count, cold_span_over_window, cold_parent_jumps_sorted)`.
    fn swttch02_cold_metrics(h: &super::super::Hierarchy, hot_min: u32) -> (usize, usize, usize, Vec<u32>) {
        let n = h.n_states();
        let mut sub_size = vec![1u32; n];
        for r in 0..n {
            let p = h.parent[r];
            if p != NONE {
                sub_size[p as usize] = sub_size[p as usize].saturating_add(sub_size[r]);
            }
        }
        let mut is_hot = vec![false; n];
        let mut hot_count = 0usize;
        for r in 0..n {
            if sub_size[r] >= hot_min {
                is_hot[r] = true;
                hot_count += 1;
            }
        }
        // Cold record positions are assigned in strictly descending CH rank order.
        let mut cold_pos = vec![NONE; n];
        let mut next_cold = hot_count as u32;
        for r in (0..n).rev() {
            if !is_hot[r] {
                cold_pos[r] = next_cold;
                next_cold += 1;
            }
        }
        let window = hot_min.min(512);
        let mut top_cold_pos = vec![NONE; n];
        let mut over_window = 0usize;
        let mut parent_jumps = Vec::with_capacity(n - hot_count);
        for r in (0..n).rev() {
            if is_hot[r] {
                continue;
            }
            let p = h.parent[r];
            if p != NONE {
                parent_jumps.push(p - r as u32);
            }
            let top = if p != NONE && !is_hot[p as usize] {
                top_cold_pos[p as usize]
            } else {
                cold_pos[r]
            };
            top_cold_pos[r] = top;
            let span = cold_pos[r] - top;
            if span > window {
                over_window += 1;
            }
        }
        parent_jumps.sort_unstable();
        (hot_count, n - hot_count, over_window, parent_jumps)
    }

    #[test]
    fn fold_local_reattachment_preserves_locality_and_supernodes() {
        // Build a 36x36 grid (1296 core junctions) with hanging dead-end trees
        // and degree-2 split chains (~3000 junctions total).
        let (mut coords, mut edges) = grid_graph(36, 36);
        let grid_n = coords.len() as u32;

        // Split every 3rd grid edge into a 2-node chain.
        let orig_edges = edges.len();
        for idx in (0..orig_edges).step_by(3) {
            let (a, b) = edges[idx];
            let pa = coords[a as usize];
            let pb = coords[b as usize];
            let m1 = coords.len() as u32;
            coords.push([(pa[0] * 2 + pb[0]) / 3, (pa[1] * 2 + pb[1]) / 3]);
            let m2 = coords.len() as u32;
            coords.push([(pa[0] + pb[0] * 2) / 3, (pa[1] + pb[1] * 2) / 3]);
            edges[idx] = (a, m1);
            edges.push((m1, m2));
            edges.push((m2, b));
        }

        // Attach a 2-node dead-end tree to every 2nd grid junction.
        for v in (0..grid_n).step_by(2) {
            let p0 = coords[v as usize];
            let d1 = coords.len() as u32;
            coords.push([p0[0] + 150, p0[1] + 200]);
            edges.push((v, d1));
            let d2 = coords.len() as u32;
            coords.push([p0[0] + 300, p0[1] + 400]);
            edges.push((d1, d2));
        }

        let p = OrderParams {
            leaf: 256,
            ..OrderParams::default()
        };
        let n = coords.len();
        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let folded = fold_junctions(&j);
        assert!(folded.peel_order.len() > 1000);
        assert!(folded.chain_nodes.len() > 1000);
        let (ord, h_full) = assert_folded_order_invariants("grid_36x36_locality", &coords, &edges, &p);

        // 1. Verify tight cold parent jumps and SWTTCH02 cold-tail span at hot_min = 512.
        let (_, cold_count, over_512, cold_jumps) = swttch02_cold_metrics(&h_full, 512);
        let p50 = cold_jumps[cold_jumps.len() / 2];
        let p90 = cold_jumps[cold_jumps.len() * 90 / 100];
        let over_pct = 100.0 * over_512 as f64 / cold_count.max(1) as f64;
        assert!(p50 <= 4 && p90 <= 64, "expected tight cold parent jumps, got p50={p50} p90={p90} (n={n})");
        assert!(over_pct < 1.0, "SWTTCH02 cold_span > 512 overflowed: {over_512}/{cold_count} ({over_pct:.2}%)");

        // 2. Build the core-only hierarchy (using expanded core weights) and verify:
        //    (a) Every separator block (`len > 1`) in `block_lens` stays 100% contiguous in `ord`.
        //    (b) Every intra-separator supernode merge in `h_core` is preserved verbatim in `h_full`.
        //    (c) Every core vertex's upward neighborhood in `h_full` is identical to `h_core`.
        let n_core = folded.core_to_orig.len();
        let core_weight = compute_core_weight(n, &folded);
        let core_coords: Vec<[i32; 2]> = folded.core_to_orig.iter().map(|&v| coords[v as usize]).collect();
        let mut core_edges_expanded = Vec::new();
        for &(u, w, cap) in &folded.core_edges {
            let cu = folded.orig_to_core[u as usize];
            let cw = folded.orig_to_core[w as usize];
            for _ in 0..cap {
                core_edges_expanded.push((cu, cw));
            }
        }
        let (cf, ca, cef, cet) = build_graph(&core_coords, &core_edges_expanded);
        let core_j = Junctions {
            coord: &core_coords,
            first_out: &cf,
            arc_de: &ca,
            edges: JunctionEdges::V4 { from: &cef, to: &cet },
        };
        let (core_order, block_lens) = dissect_blocks(&core_j, Cell::whole(&core_j), &core_weight, &p.clamped());
        let h_core = super::super::junction_hierarchy(&core_j, &core_order).unwrap();

        let st_core = super::super::SupernodeTree::new(&h_core);
        let st_full = super::super::SupernodeTree::new(&h_full);
        let mut off = 0usize;
        let mut intra_sep_merges = 0usize;
        for &len in &block_lens {
            let len = len as usize;
            let first_orig = folded.core_to_orig[core_order[off] as usize];
            let first_full_rank = h_full.rank[first_orig as usize] as usize;
            for k in 0..len {
                let orig = folded.core_to_orig[core_order[off + k] as usize];
                assert_eq!(ord[first_full_rank + k], orig, "core block of size {len} was split in final order");
                if k + 1 < len && st_core.supernode_of((off + k) as u32) == st_core.supernode_of((off + k + 1) as u32) {
                    assert_eq!(
                        st_full.supernode_of((first_full_rank + k) as u32),
                        st_full.supernode_of((first_full_rank + k + 1) as u32),
                        "intra-separator supernode merge broken at core rank {}",
                        off + k
                    );
                    intra_sep_merges += 1;
                }
            }
            off += len;
        }
        assert_eq!(off, n_core);
        assert!(intra_sep_merges > 100, "expected substantial intra-separator supernode merges on 36x36 grid");

        // Check every core vertex's upward neighborhood matches `h_core` verbatim!
        for cu in 0..n_core {
            let orig_u = folded.core_to_orig[cu] as usize;
            let r_core = h_core.rank[cu];
            let r_full = h_full.rank[orig_u];
            let want_up: Vec<u32> = h_core
                .up(r_core)
                .iter()
                .map(|&rcw| {
                    let cw = core_order[rcw as usize];
                    h_full.rank[folded.core_to_orig[cw as usize] as usize]
                })
                .collect();
            assert_eq!(h_full.up(r_full), want_up.as_slice(), "core vertex {cu} upward arcs altered");
        }

        // Check SupernodeTree retains full separator widths and wide-supernode coverage!
        let stat_core = st_core.stats(&h_core);
        let stat_full = st_full.stats(&h_full);
        assert!(stat_core.max_width >= 36, "expected >=36 supernode width on 36x36 grid");
        assert!(stat_full.max_width >= 36, "separator supernode width shrank below 36: {}", stat_full.max_width);
        assert!(
            stat_full.tris_width_ge_2 * 100 >= stat_core.tris_width_ge_2 * 90,
            "supernode width>=2 triangle coverage shrank unexpectedly: full {} vs core {}",
            stat_full.tris_width_ge_2,
            stat_core.tris_width_ge_2
        );

        // 3. Verify determinism across 1, 2, 4, 8 threads.
        for threads in [1, 2, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            assert_eq!(pool.install(|| junction_order(&j, &p)), ord, "determinism mismatch at {threads} threads");
        }
    }

    #[test]
    fn fold_deep_dead_end_path_bounds_depth_and_hot_prefix() {
        let p = OrderParams::default();

        // 1. Isolated 2,000-node dead-end path.
        let n_path = 2000usize;
        let path_coords: Vec<[i32; 2]> = (0..n_path).map(|i| [i as i32 * 100, 0]).collect();
        let path_edges: Vec<(u32, u32)> = (0..n_path as u32 - 1).map(|i| (i, i + 1)).collect();
        let (_, h_iso) = assert_folded_order_invariants("path_2000_isolated", &path_coords, &path_edges, &p);
        assert!(
            h_iso.depth().0 <= 64,
            "2000-node isolated dead-end path depth must stay O(log L) + MAX_PEEL_DEPTH, got {}",
            h_iso.depth().0
        );
        let (hot_iso, _, _, _) = swttch02_cold_metrics(&h_iso, 512);
        assert!(
            hot_iso <= 16,
            "2000-node isolated dead-end path bloated SWTTCH02 hot prefix: hot_count={hot_iso}"
        );

        // 2. 2,000-node dead-end stem hanging off a 10x10 core grid.
        let (mut coords, mut edges) = grid_graph(10, 10);
        let mut prev = 0u32;
        for step in 0..n_path {
            let v = coords.len() as u32;
            coords.push([-(step as i32 + 1) * 100, 0]);
            edges.push((prev, v));
            prev = v;
        }
        let (_, h_conn) = assert_folded_order_invariants("path_2000_connected", &coords, &edges, &p);
        assert!(
            h_conn.depth().0 <= 64,
            "2000-node connected dead-end stem depth exceeded 64: got {}",
            h_conn.depth().0
        );
        let (hot_conn, _, _, _) = swttch02_cold_metrics(&h_conn, 512);
        assert!(
            hot_conn <= 64,
            "2000-node connected dead-end stem bloated SWTTCH02 hot prefix: hot_count={hot_conn}"
        );

        // 3. 2,000-node caterpillar tree (1,000 spine + 1,000 leaves).
        let mut cat_coords = Vec::with_capacity(2000);
        let mut cat_edges = Vec::with_capacity(1999);
        for i in 0..1000u32 {
            cat_coords.push([i as i32 * 100, 0]);
            if i > 0 {
                cat_edges.push((i - 1, i));
            }
        }
        for i in 0..1000u32 {
            let leaf = cat_coords.len() as u32;
            cat_coords.push([i as i32 * 100, 100]);
            cat_edges.push((i, leaf));
        }
        let (_, h_cat) = assert_folded_order_invariants("caterpillar_2000", &cat_coords, &cat_edges, &p);
        assert!(h_cat.depth().0 <= 64, "2000-node caterpillar depth exceeded 64: got {}", h_cat.depth().0);
        let (hot_cat, _, _, _) = swttch02_cold_metrics(&h_cat, 512);
        assert!(hot_cat <= 16, "2000-node caterpillar bloated SWTTCH02 hot prefix: hot_count={hot_cat}");

        // 4. 100%-core torus fast path (0 peeled, 0 chains): bit-identical to raw dissect.
        let side = 10usize;
        let mut torus_coords = Vec::with_capacity(side * side);
        let mut torus_edges = Vec::new();
        for y in 0..side {
            for x in 0..side {
                torus_coords.push([x as i32 * 1000, y as i32 * 1000]);
                let v = (y * side + x) as u32;
                let right = (y * side + (x + 1) % side) as u32;
                let down = (((y + 1) % side) * side + x) as u32;
                torus_edges.push((v, right));
                torus_edges.push((v, down));
            }
        }
        let (tf, ta, tef, tet) = build_graph(&torus_coords, &torus_edges);
        let tj = Junctions {
            coord: &torus_coords,
            first_out: &tf,
            arc_de: &ta,
            edges: JunctionEdges::V4 { from: &tef, to: &tet },
        };
        let tp = OrderParams {
            leaf: 8,
            ..OrderParams::default()
        };
        assert_eq!(
            junction_order(&tj, &tp),
            dissect(&tj, Places::Junctions, Cell::whole(&tj), &tp.clamped()),
            "100%-core fast path must match raw dissect bit-for-bit"
        );
    }

    #[test]
    fn compute_core_weight_counts_deep_dead_end_subtrees_and_chains_exactly() {
        // Two K4 core cliques: A = {0, 1, 2, 3}, B = {4, 5, 6, 7}.
        // - Deep branching dead-end tree of 6 vertices attached directly to core 0:
        //   0 -- 8 -- 9 -- 10 -- 11, and 9 -- 12 -- 13 (weight[0] = 1 + 6 = 7).
        // - Degree-2 chain 3 -- 14 -- 15 -- 4 with a depth-3 dead-end path hanging off 14:
        //   14 -- 16 -- 17 -- 18 (total chain weight = 2 + 3 = 5 -> split 3 to core 3, 2 to core 4).
        // - Self-looping chain 7 -- 19 -- 20 -- 7 with a depth-2 dead end off 20:
        //   20 -- 21 -- 22 (total self-loop weight = 2 + 2 = 4 -> all 4 to core 7 -> weight[7] = 5).
        // - Isolated dead-end tree {23, 24, 25} (3 vertices, excluded from core weights).
        let n = 26usize;
        let coords: Vec<[i32; 2]> = (0..n).map(|i| [i as i32 * 1000, 0]).collect();
        let mut edges = Vec::new();
        for base in [0u32, 4] {
            for a in 0..4 {
                for b in (a + 1)..4 {
                    edges.push((base + a, base + b));
                }
            }
        }
        // Core 0 branching dead-end tree (6 nodes: 8..=13)
        edges.extend([(0, 8), (8, 9), (9, 10), (10, 11), (9, 12), (12, 13)]);
        // Chain 3 - 14 - 15 - 4 with depth-3 dead end 14 - 16 - 17 - 18 (total 5 nodes)
        edges.extend([(3, 14), (14, 15), (15, 4), (14, 16), (16, 17), (17, 18)]);
        // Self-looping chain 7 - 19 - 20 - 7 with depth-2 dead end 20 - 21 - 22 (total 4 nodes)
        edges.extend([(7, 19), (19, 20), (20, 7), (20, 21), (21, 22)]);
        // Isolated dead-end tree (3 nodes: 23, 24, 25)
        edges.extend([(23, 24), (24, 25)]);

        let (first_out, arc_de, edge_from, edge_to) = build_graph(&coords, &edges);
        let j = Junctions {
            coord: &coords,
            first_out: &first_out,
            arc_de: &arc_de,
            edges: JunctionEdges::V4 {
                from: &edge_from,
                to: &edge_to,
            },
        };
        let folded = fold_junctions(&j);
        assert_eq!(folded.core_to_orig, vec![0, 1, 2, 3, 4, 5, 6, 7]);
        let weight = compute_core_weight(n, &folded);
        assert_eq!(weight, vec![7, 1, 1, 4, 3, 1, 1, 5], "exact core weights including deep dead ends and chains");
        let n_iso_peeled = 3usize;
        assert_eq!(weight.iter().sum::<u32>() as usize, n - n_iso_peeled);
    }

    #[test]
    fn fold_cch_potentials_and_turn_table_parity() {
        use crate::cost::{Metric, Params};
        use crate::hierarchy::customize::{self, Encoding, Potentials};
        use crate::hierarchy::{self, Pool, turn_table, weights};
        use crate::search::Search;
        use std::sync::Arc;

        // Build a jittered 10x10 network with split chains, dead-end trees,
        // parallel streets, a self-loop, an isolated ring, and an isolated node.
        let side = 10i32;
        let mut nodes: Vec<[i32; 2]> = Vec::new();
        for y in 0..side {
            for x in 0..side {
                nodes.push([-900_000_000 + x * 4000, 380_000_000 + y * 3000]);
            }
        }
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for y in 0..side {
            for x in 0..side {
                let v = (y * side + x) as u32;
                if x + 1 < side {
                    edges.push((v, v + 1));
                }
                if y + 1 < side {
                    edges.push((v, v + side as u32));
                }
            }
        }
        // Split every 4th edge into a degree-2 chain.
        let orig = edges.len();
        for idx in (0..orig).step_by(4) {
            let (a, b) = edges[idx];
            let (pa, pb) = (nodes[a as usize], nodes[b as usize]);
            let m = nodes.len() as u32;
            nodes.push([(pa[0] + pb[0]) / 2, (pa[1] + pb[1]) / 2]);
            edges[idx] = (a, m);
            edges.push((m, b));
        }
        // Hanging dead-end trees on both grid nodes and chain nodes.
        for v in (0..nodes.len() as u32).step_by(5) {
            let p0 = nodes[v as usize];
            let d1 = nodes.len() as u32;
            nodes.push([p0[0] + 600, p0[1] + 900]);
            edges.push((v, d1));
            let d2 = nodes.len() as u32;
            nodes.push([p0[0] + 1200, p0[1] + 1500]);
            edges.push((d1, d2));
        }
        // Parallel edge, self-loop, isolated ring, isolated node.
        edges.push((0, 1));
        let ring = nodes.len() as u32;
        nodes.extend([
            [-895_000_000, 375_000_000],
            [-894_995_000, 375_000_000],
            [-894_997_000, 375_005_000],
            [-894_000_000, 375_000_000], // isolated node
        ]);
        edges.extend([(ring, ring + 1), (ring + 1, ring + 2), (ring + 2, ring)]);

        let mut net = crate::test_support::Network::new(&nodes);
        for &(a, b) in &edges {
            net.edge(a, b);
        }
        let p0 = nodes[0];
        net.edge(0, 0).shape = vec![p0, [p0[0] + 400, p0[1] - 400], [p0[0] - 400, p0[1] - 400], p0];
        let g = net.build();
        let j = Junctions::of(&g);
        let p = OrderParams {
            leaf: 8,
            ..OrderParams::default()
        };
        let ord = junction_order(&j, &p);
        let h = Arc::new(hierarchy::junction_hierarchy(&j, &ord).unwrap());
        let down = h.down();
        h.validate(&down).unwrap();

        let dir = std::env::temp_dir().join(format!("sw-fold-tt-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hier_path = dir.join("g.swmap.hier");
        h.write_with_down(&down, &hier_path, &serde_json::json!({"graph": hierarchy::stamp_of(&g)}))
            .unwrap();
        let id = h.id();
        let prep = customize::TopologyPrep::new(&h);

        // Verify parity for V1 (`SWTTCH01`), V2 (`SWTTCH02`, hot_min=16 exercising both hot & cold),
        // and V2 (`SWTTCH02`, hot_min=512 default).
        let mut rng = 0x517cc1b7u32;
        let mut next = |m: u32| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng % m
        };
        let ne = g.n_edges() as u32;
        let queries: Vec<_> = (0..30)
            .map(|_| {
                (
                    crate::test_support::at(&g, next(ne), next(11) as f64 / 10.0),
                    crate::test_support::at(&g, next(ne), next(11) as f64 / 10.0),
                )
            })
            .collect();
        let (mut plain, mut pot_s, mut tt_s) = (Search::new(&g), Search::new(&g), Search::new(&g));
        for format in [
            turn_table::TtFormat::V1,
            turn_table::TtFormat::V2 { hot_min: 16 },
            turn_table::TtFormat::V2 { hot_min: 512 },
        ] {
            for name in ["safer", "direct", "walk-direct"] {
                let params = Params::builtin(name, None).unwrap();
                let wp = weights::Profile::of(&g, name, &params);
                let wc = weights::customize(&g, &h, &down, &wp);
                weights::write(&weights::path_for(&hier_path, &wp), &g, &id, &wp, &wc, &serde_json::json!({})).unwrap();
                let tp = turn_table::Profile::of(&g, name, &params).unwrap();
                turn_table::customize_to_file_with_prep_format(
                    &turn_table::path_for(&hier_path, &tp),
                    &g,
                    &h,
                    &id,
                    &tp,
                    true,
                    format.clone(),
                    &prep,
                    &serde_json::json!({}),
                    Some(&dir),
                    &|| false,
                )
                .unwrap()
                .unwrap();
            }
            let pool = Pool::load(&hier_path, &g).unwrap();
            assert!(pool.refused.is_empty(), "refused files for {format:?}: {:?}", pool.refused);

            for name in ["safer", "direct", "walk-direct"] {
                let mut params = Params::builtin(name, None).unwrap();
                params.sides = false;
                params.long_leg_m = 0.0;
                params.long_leg_weight = 1.0;
                let m_plain = Metric::cached(&g, params.clone());
                let w = customize::direction_weights(&Metric::lazy(&g, params.clone()), !params.foot);
                let m_pot = m_plain.clone().with_potential(Some(hierarchy::Estimate::exact(Arc::new(Potentials::customize(
                    h.clone(),
                    &j,
                    &w,
                    Encoding::F32,
                )))));
                let m_tt = m_plain.clone().with_turn_table(pool.turn_table_for(&g, &params));
                assert!(m_tt.turn_table.is_some(), "{name} ({format:?}) turn table must load");
                for (src, dst) in &queries {
                    let want = plain.route(&g, &m_plain, src, dst);
                    let got_pot = pot_s.route(&g, &m_pot, src, dst);
                    let got_tt = tt_s.route(&g, &m_tt, src, dst);
                    assert_eq!(got_pot.is_some(), want.is_some(), "{name} ({format:?}) potential reachability");
                    assert_eq!(got_tt.is_some(), want.is_some(), "{name} ({format:?}) turn-table reachability");
                    if let (Some(w), Some(gp), Some(gt)) = (want, got_pot, got_tt) {
                        crate::test_support::close(f64::from(gp.weight), f64::from(w.weight), &format!("{name} {format:?} pot"));
                        crate::test_support::close(f64::from(gt.weight), f64::from(w.weight), &format!("{name} {format:?} tt"));
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
