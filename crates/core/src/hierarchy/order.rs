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
//! On junctions alone (`junction_order`), a separator is the fewest
//! junctions touching every cut stretch (a minimum vertex cover of the
//! cut), and a leaf's junctions go by minimum degree. Weighing each junction
//! by its degree instead, as the junction lift weighs it by its arriving
//! states, made 4.6-5.8% more arcs on Missouri and California graphs.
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
            "method": "nested dissection of junctions by inertial flow, separators of fewest junctions, minimum degree in leaves",
            "leaf": self.leaf,
            "balance": self.balance,
            "directions": 4,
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
pub fn junction_order(j: &Junctions, p: &OrderParams) -> Vec<u32> {
    dissect(j, Places::Junctions, Cell::whole(j), &p.clamped())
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
            assert_eq!(
                source_side(&cell, role, None).unwrap(),
                reference_source_side(&cell, role),
                "edge case {idx}"
            );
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

                let got_order = pool.install(|| junction_order(&j, &p));
                assert_eq!(got_order, want_order, "{name} order mismatch t={threads}");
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
            let p = OrderParams {
                lift,
                leaf: 8,
                balance: 0.25,
            };
            let want = reference_dissect(&j, Places::States(&u, lift), Cell::whole(&j), &p);
            for threads in [1, 2, 4, 8] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let got = pool.install(|| order(&u, &p));
                assert_eq!(got, want, "lift={lift:?} t={threads}");
            }
        }
    }
}
