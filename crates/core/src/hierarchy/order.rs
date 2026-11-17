//! The order: nested dissection of the junction graph by inertial flow
//! (Schild and Sommer, SEA 2015), of the junctions themselves (milestone 2:
//! the node-based hierarchy) or lifted to states (long-trips.md 2.2, the
//! turn-expanded hierarchy milestone 1 measured).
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
//! states, made 4.6-5.8% more arcs (Missouri, California; local benchmarks,
//! "Long trips' hierarchy, milestone 2").
//!
//! Two ways to lift the junction graph's cuts to states (`Lift`):
//!
//! - `Junction`, the design's rule (2.2 step 2): the separator is a set of
//!   junctions (the lightest cover of the cut's stretches), and every state
//!   takes the place of the junction it arrives at.
//! - `Stretch`: the separator is the cut's stretches, both directions and
//!   their clones. A stretch is a state of the expanded graph, so a cut of
//!   the junction graph's stretches is a separator of the states as it is.
//!   The default: 24-30% fewer arcs (local benchmarks, "Long trips'
//!   hierarchy, milestone 1"), since a cut stretch costs two states and a
//!   separator junction every state arriving at it.
//!
//! Deterministic: every tie is broken by id, and subproblems run in parallel
//! (rayon) but are joined in a fixed order, so any number of threads gives
//! the same order.

use super::{Junctions, Union};
use crate::graph::NONE;
use rayon::prelude::*;
use std::ops::Range;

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
            leaf: 64,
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

fn best_cut(j: &Junctions, places: Places, cell: &Cell, p: &OrderParams) -> Cut {
    let n = cell.n();
    let lat = cell.ids.iter().map(|&v| f64::from(j.coord[v as usize][1])).sum::<f64>() / n as f64 * 1e-7;
    let k = lat.to_radians().cos();
    let xy: Vec<[f64; 2]> = cell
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
    let cuts: Vec<Cut> = (0..4)
        .into_par_iter()
        .map(|i| {
            let [a, b] = directions[i];
            let key: Vec<f64> = xy.iter().map(|c| c[0] * a + c[1] * b).collect();
            let mut by: Vec<u32> = (0..n as u32).collect();
            by.sort_unstable_by(|&x, &y| key[x as usize].total_cmp(&key[y as usize]).then(x.cmp(&y)));
            let mut role = vec![0u8; n];
            for &v in &by[..q] {
                role[v as usize] = SOURCE;
            }
            for &v in &by[n - q..] {
                role[v as usize] = SINK;
            }
            cut_between(places, cell, &role)
        })
        .collect();
    cuts.into_iter().min_by_key(|c| (c.cost, c.larger)).unwrap()
}

const SOURCE: u8 = 1;
const SINK: u8 = 2;

fn cut_between(places: Places, cell: &Cell, role: &[u8]) -> Cut {
    let source = source_side(cell, role);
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
    Cut {
        larger: a.max(cell.n() - a),
        source,
        entries,
        cover,
        cost,
    }
}

/// Dinic's maximum flow from the sources to the sinks, a unit of capacity
/// each way along every stretch; returns the junctions still reachable from
/// the sources when it's done (the minimum cut's sources' side).
fn source_side(cell: &Cell, role: &[u8]) -> Vec<bool> {
    let n = cell.n();
    let mut flow = vec![0i8; cell.adj.len()];
    let mut level = vec![NONE; n];
    let mut next = vec![0u32; n];
    let mut queue: Vec<u32> = Vec::with_capacity(n);
    let sources: Vec<u32> = (0..n as u32).filter(|&v| role[v as usize] == SOURCE).collect();
    let mut path: Vec<u32> = Vec::new();
    loop {
        // Levels by breadth-first search over what can still carry flow.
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
        // A blocking flow along the levels, by depth-first search.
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
