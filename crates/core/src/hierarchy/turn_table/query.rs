//! Direct Turn-Table CCH elimination-tree bidirectional query, zero-overhead
//! lower-triangle witness unpacking, and exact via-ban verification (#273).

use super::{Entry, LoopEntry, TurnTable, WIDE_PORT, arc_count, public_weight, unpack_ports};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::search::{Found, SearchControl, SearchStopped, Snap, portion};

/// Outcome of attempting a Turn-Table CCH query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Answered directly by Turn-Table CCH (0 via-ban violations).
    Used,
    /// Unpacked optimal 1-junction-turn path violated a multi-edge via-ban;
    /// caller falls back to A*.
    ViaBanFallback,
    /// Query was not eligible for Turn-Table CCH (overlay, sides, private ends,
    /// missing table, car_turn_per_km, etc.).
    Ineligible,
    /// Car query found no public route; caller checks `car::Ends` / A*.
    NoPublicRoute,
    /// Defensive fallback if unpacking/verification ever detected an anomaly.
    UnpackFallback,
}

/// Result returned by `Query::route`.
pub enum QueryResult {
    /// Provably optimal route found.
    Found(Found),
    /// Provably disconnected on the public network (no route exists).
    NoRoute { settled: usize },
    /// Stopped by cancellation or work budget.
    Stopped { reason: SearchStopped, settled: usize },
    /// Caller must fall back to A* (with reason and nodes settled before fallback).
    Fallback { reason: Outcome, settled: usize },
}

#[derive(Clone, Copy)]
pub(crate) struct FwdParent {
    /// `NONE` for a start seed (`from_out_port` holds 0/1 selecting `sf`/`sb`).
    pub(crate) from_rank: u32,
    pub(crate) w: f32,
    pub(crate) from_in_port: u16,
    pub(crate) from_out_port: u16,
}

impl FwdParent {
    pub(crate) const EMPTY: Self = Self {
        from_rank: NONE,
        w: 0.0,
        from_in_port: 0,
        from_out_port: 0,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct BwdParent {
    /// `NONE` for an end seed (`to_in_port` holds 0/1 selecting `tf`/`tb`).
    pub(crate) to_rank: u32,
    pub(crate) w: f32,
    pub(crate) to_in_port: u16,
    pub(crate) to_out_port: u16,
}

impl BwdParent {
    pub(crate) const EMPTY: Self = Self {
        to_rank: NONE,
        w: 0.0,
        to_in_port: 0,
        to_out_port: 0,
    };
}

#[derive(Clone, Copy)]
struct NodeSlot {
    dist_off: u32,
    min_dist: f32,
    counted: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ShortcutStep {
    pub(crate) u: u32,
    pub(crate) v: u32,
    pub(crate) out_port: u16,
    pub(crate) in_port: u16,
    pub(crate) w: f32,
    /// Incoming port at `u` before taking `out_port` (for unpacking `T^*_u`).
    pub(crate) turn_in_u: u16,
    /// Outgoing port at `v` after arriving on `in_port` (for unpacking `T^*_v`).
    pub(crate) turn_out_v: u16,
}

/// Initial power-of-2 capacity of `RankMap` (4,096 × 8 bytes = 32 KiB per
/// direction, L1/L2 cache resident with zero page-box thrashing).
const RANK_MAP_INITIAL_CAP: usize = 4096;

/// Retention budget for an idle `Query` workspace before `trim()` shrinks
/// scratch buffers back to their compact baseline.
const QUERY_MAX_BYTES_KEPT: usize = 512 * 1024;

#[inline(always)]
fn hash_rank(mut x: u32, mask: usize) -> usize {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    (x as usize) & mask
}

/// Reusable open-addressed map `rank (u32) -> slot index (u32)` cleared in
/// `O(touched)` time without linear-probe tombstone hazards.
#[derive(Default)]
struct RankMap {
    /// `(rank, slot_id)` with `rank == NONE` for empty buckets. Always empty or power-of-2.
    entries: Vec<(u32, u32)>,
    /// Occupied bucket indices in `entries`, enabling O(touched) clear and rehash.
    touched: Vec<u32>,
}

impl RankMap {
    #[inline]
    fn get(&self, rank: u32) -> u32 {
        if self.entries.is_empty() {
            return NONE;
        }
        let mask = self.entries.len() - 1;
        let mut idx = hash_rank(rank, mask);
        loop {
            let (k, v) = self.entries[idx];
            if k == rank {
                return v;
            }
            if k == NONE {
                return NONE;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    fn insert(&mut self, rank: u32, val: u32) {
        debug_assert_ne!(rank, NONE);
        if self.entries.is_empty() {
            self.entries = vec![(NONE, NONE); RANK_MAP_INITIAL_CAP];
        } else if (self.touched.len() + 1) * 2 > self.entries.len() {
            self.grow();
        }
        let mask = self.entries.len() - 1;
        let mut idx = hash_rank(rank, mask);
        loop {
            let k = self.entries[idx].0;
            if k == NONE {
                self.entries[idx] = (rank, val);
                self.touched.push(idx as u32);
                return;
            }
            if k == rank {
                self.entries[idx].1 = val;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let new_cap = (self.entries.len() * 2).max(RANK_MAP_INITIAL_CAP);
        let mut next = vec![(NONE, NONE); new_cap];
        let mask = new_cap - 1;
        for slot_idx in &mut self.touched {
            let (k, v) = self.entries[*slot_idx as usize];
            let mut idx = hash_rank(k, mask);
            while next[idx].0 != NONE {
                idx = (idx + 1) & mask;
            }
            next[idx] = (k, v);
            *slot_idx = idx as u32;
        }
        self.entries = next;
    }

    #[inline]
    fn clear(&mut self) {
        for &idx in &self.touched {
            self.entries[idx as usize] = (NONE, NONE);
        }
        self.touched.clear();
    }

    fn trim(&mut self) {
        self.clear();
        if self.entries.len() > RANK_MAP_INITIAL_CAP {
            self.entries = vec![(NONE, NONE); RANK_MAP_INITIAL_CAP];
        }
        if self.touched.capacity() > RANK_MAP_INITIAL_CAP {
            self.touched.shrink_to(RANK_MAP_INITIAL_CAP);
        }
    }

    fn bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(u32, u32)>() + self.touched.capacity() * std::mem::size_of::<u32>()
    }
}

#[derive(Clone, Copy)]
enum UnpackTask {
    EmitEdge(u32),
    Shortcut {
        u: u32,
        v: u32,
        a: u16,
        b: u16,
        expected_w: f32,
        upward: bool,
    },
    TurnLoop {
        z: u32,
        p: u16,
        q: u16,
    },
    FinishCache {
        key: (u32, u32, u16, u16),
        start_len: usize,
    },
}

#[derive(Clone, Copy)]
enum LoopWitness {
    None,
    SelfLoop(u32),
    Excursion { w: u32, p_w: u16, q_w: u16, w1: f32, w2: f32 },
}

/// Reusable heap-allocated scratch space for iterative shortcut and loop unpacking.
#[derive(Default)]
struct UnpackScratch {
    stack: Vec<UnpackTask>,
    left: Vec<(u16, f32)>,
    right: Vec<(u16, f32)>,
    loop_t_raw: Vec<f64>,
    loop_turns: Vec<f32>,
    loop_cost: Vec<f64>,
    loop_wit: Vec<LoopWitness>,
    loop_down_entries: Vec<Entry>,
    loop_up_entries: Vec<Entry>,
    loop_dist: Vec<(f64, u32)>,
    loop_prev: Vec<usize>,
    loop_visited: Vec<bool>,
    loop_path: Vec<usize>,
}

impl UnpackScratch {
    fn bytes(&self) -> usize {
        self.stack.capacity() * std::mem::size_of::<UnpackTask>()
            + (self.left.capacity() + self.right.capacity()) * std::mem::size_of::<(u16, f32)>()
            + (self.loop_t_raw.capacity() + self.loop_cost.capacity()) * std::mem::size_of::<f64>()
            + self.loop_turns.capacity() * std::mem::size_of::<f32>()
            + self.loop_wit.capacity() * std::mem::size_of::<LoopWitness>()
            + (self.loop_down_entries.capacity() + self.loop_up_entries.capacity()) * std::mem::size_of::<Entry>()
            + self.loop_dist.capacity() * std::mem::size_of::<(f64, u32)>()
            + (self.loop_prev.capacity() + self.loop_path.capacity()) * std::mem::size_of::<usize>()
            + self.loop_visited.capacity() * std::mem::size_of::<bool>()
    }
}

/// Reusable scratch space for Turn-Table CCH queries (lives inside `Search`).
#[derive(Default)]
pub struct Query {
    /// Maps rank -> index in `nodes_f` (`NONE` when untouched).
    slot_f: RankMap,
    /// Maps rank -> index in `nodes_b` (`NONE` when untouched).
    slot_b: RankMap,
    nodes_f: Vec<NodeSlot>,
    nodes_b: Vec<NodeSlot>,
    dist_f: Vec<f32>,
    parent_f: Vec<FwdParent>,
    dist_b: Vec<f32>,
    parent_b: Vec<BwdParent>,
    out_f: Vec<f32>,
    best_in_p: Vec<u16>,
    in_b: Vec<f32>,
    best_out_q: Vec<u16>,
    turns: Vec<f32>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    unpack: UnpackScratch,
}

impl Query {
    pub fn bytes(&self) -> usize {
        self.slot_f.bytes()
            + self.slot_b.bytes()
            + (self.nodes_f.capacity() + self.nodes_b.capacity()) * std::mem::size_of::<NodeSlot>()
            + self.dist_f.capacity() * 4
            + self.parent_f.capacity() * std::mem::size_of::<FwdParent>()
            + self.dist_b.capacity() * 4
            + self.parent_b.capacity() * std::mem::size_of::<BwdParent>()
            + (self.out_f.capacity() + self.in_b.capacity() + self.turns.capacity()) * 4
            + (self.best_in_p.capacity() + self.best_out_q.capacity()) * 2
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.unpack.bytes()
    }

    pub fn trim(&mut self) {
        self.slot_f.trim();
        self.slot_b.trim();
        if self.bytes() > QUERY_MAX_BYTES_KEPT {
            let slot_f = std::mem::take(&mut self.slot_f);
            let slot_b = std::mem::take(&mut self.slot_b);
            *self = Self {
                slot_f,
                slot_b,
                ..Self::default()
            };
        }
    }

    fn reset(&mut self) {
        self.slot_f.clear();
        self.slot_b.clear();
        self.nodes_f.clear();
        self.nodes_b.clear();
        self.dist_f.clear();
        self.parent_f.clear();
        self.dist_b.clear();
        self.parent_b.clear();
    }

    #[inline]
    fn ensure_fwd_node(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_f.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_f.len();
        let dist_off = self.dist_f.len() as u32;
        self.slot_f.insert(r, id as u32);
        self.nodes_f.push(NodeSlot {
            dist_off,
            min_dist: INF,
            counted: false,
        });
        self.dist_f.resize(self.dist_f.len() + deg, INF);
        self.parent_f.resize(self.parent_f.len() + deg, FwdParent::EMPTY);
        id
    }

    #[inline]
    fn ensure_bwd_node(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_b.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_b.len();
        let dist_off = self.dist_b.len() as u32;
        self.slot_b.insert(r, id as u32);
        self.nodes_b.push(NodeSlot {
            dist_off,
            min_dist: INF,
            counted: false,
        });
        self.dist_b.resize(self.dist_b.len() + deg, INF);
        self.parent_b.resize(self.parent_b.len() + deg, BwdParent::EMPTY);
        id
    }

    /// Runs a direct Turn-Table CCH query using lazy 4-way elimination-tree
    /// merging with exact `active_f == 0 || active_b == 0` early termination,
    /// unpacks the optimal route, checks via-bans, and verifies exact `Metric` cost.
    pub fn route(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, src: &Snap, dst: &Snap, control: &SearchControl) -> QueryResult {
        let h = &*tt.topology;
        let order = tt.order();
        self.reset();

        let (es, et) = (src.edge, dst.edge);
        let (sf, sb) = (es * 2, es * 2 + 1);
        let (tf, tb) = (et * 2, et * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);
        let w_tf = public_weight(g, m, tf);
        let w_tb = public_weight(g, m, tb);

        let mut best = INF;
        let mut same_edge_de: Option<u32> = None;

        // Direct single-stretch path when `src` and `dst` lie on the same stretch.
        if es == et {
            if dst.frac >= src.frac && w_sf.is_finite() {
                best = portion(w_sf, dst.frac - src.frac);
                same_edge_de = Some(sf);
            }
            if dst.frac <= src.frac && w_sb.is_finite() {
                let c = portion(w_sb, src.frac - dst.frac);
                if c < best {
                    best = c;
                    same_edge_de = Some(sb);
                }
            }
        }

        // Up to 4 parent-chain cursors (strictly ascending by rank).
        let mut chains = [NONE; 4];
        let mut active_f = 0usize;
        let mut active_b = 0usize;

        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_fwd_node(r, arcs.len());
            let off = self.nodes_f[id].dist_off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                self.parent_f[off + port] = FwdParent {
                    from_rank: NONE,
                    w: 0.0,
                    from_in_port: 0,
                    from_out_port: idx as u16,
                };
                if cost < self.nodes_f[id].min_dist {
                    self.nodes_f[id].min_dist = cost;
                }
                if !self.nodes_f[id].counted {
                    self.nodes_f[id].counted = true;
                    active_f += 1;
                }
            }
            chains[idx] = r;
        }

        for (idx, (de, w, share)) in [(tf, w_tf, dst.frac), (tb, w_tb, 1.0 - dst.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            if cost >= best {
                continue;
            }
            let v = g.tail(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_bwd_node(r, arcs.len());
            let off = self.nodes_b[id].dist_off as usize;
            if cost < self.dist_b[off + port] {
                self.dist_b[off + port] = cost;
                self.parent_b[off + port] = BwdParent {
                    to_rank: NONE,
                    w: 0.0,
                    to_in_port: idx as u16,
                    to_out_port: 0,
                };
                if cost < self.nodes_b[id].min_dist {
                    self.nodes_b[id].min_dist = cost;
                }
                if !self.nodes_b[id].counted {
                    self.nodes_b[id].counted = true;
                    active_b += 1;
                }
            }
            chains[2 + idx] = r;
        }

        // Deduplicate initial cursors so coincident chains advance once.
        for i in 0..4 {
            if chains[i] != NONE && chains[..i].contains(&chains[i]) {
                chains[i] = NONE;
            }
        }

        let mut settled = 0usize;
        let mut meet: Option<(u32, u16, u16)> = None;
        let mut work = control.batch();

        while active_f > 0 && active_b > 0 {
            // Pick the lowest rank across the up to 4 ascending parent chains.
            let x = chains[0].min(chains[1]).min(chains[2]).min(chains[3]);
            if x == NONE {
                break;
            }
            let next_p = h.parent[x as usize];
            let mut merged = false;
            for c in &mut chains {
                if *c == x {
                    *c = if merged { NONE } else { next_p };
                    merged = true;
                }
            }
            // Deduplicate `next_p` if another cursor is already sitting on it.
            if next_p != NONE {
                let mut seen = false;
                for c in &mut chains {
                    if *c == next_p {
                        if seen {
                            *c = NONE;
                        } else {
                            seen = true;
                        }
                    }
                }
            }

            let f_id = self.slot_f.get(x);
            let b_id = self.slot_b.get(x);
            let f_active = if f_id != NONE {
                let slot = &mut self.nodes_f[f_id as usize];
                if slot.counted {
                    slot.counted = false;
                    active_f -= 1;
                    slot.min_dist < best
                } else {
                    false
                }
            } else {
                false
            };
            let b_active = if b_id != NONE {
                let slot = &mut self.nodes_b[b_id as usize];
                if slot.counted {
                    slot.counted = false;
                    active_b -= 1;
                    slot.min_dist < best
                } else {
                    false
                }
            } else {
                false
            };
            if !f_active && !b_active {
                continue;
            }
            if let Some(reason) = work.settle(settled) {
                return QueryResult::Stopped { reason, settled };
            }
            settled += 1;
            let v = order[x as usize];
            let arcs = g.out_arcs(v);
            let d = arcs.len();
            let loops = tt.loops_at(x);

            // Forward processing at `x`: apply `T^*_x`, check meeting, prune active counts, relax upward.
            if f_active {
                let up_lo = tt.up_node_first[x as usize] as usize;
                let up_hi = tt.up_node_first[x as usize + 1] as usize;
                let can_meet = b_id != NONE && self.nodes_b[b_id as usize].min_dist < best;
                if can_meet || up_lo < up_hi {
                    let f_lo = self.nodes_f[f_id as usize].dist_off as usize;
                    self.out_f.clear();
                    self.out_f.resize(d, INF);
                    self.best_in_p.clear();
                    self.best_in_p.resize(d, 0);

                    let up_ports = &*tt.up_ports;
                    let up_wide = &*tt.up_wide;
                    let mut q_mask = 0u16;
                    let use_q_mask = d <= 16;
                    if use_q_mask {
                        if up_wide.is_empty() {
                            for &code in &up_ports[up_lo..up_hi] {
                                q_mask |= 1u16 << (code >> 4);
                            }
                        } else {
                            for (rel, &code) in up_ports[up_lo..up_hi].iter().enumerate() {
                                let a = if code != WIDE_PORT {
                                    code >> 4
                                } else {
                                    unpack_ports(code, up_lo + rel, up_wide).0 as u8
                                };
                                q_mask |= 1u16 << a;
                            }
                        }
                        if can_meet {
                            let b_lo = self.nodes_b[b_id as usize].dist_off as usize;
                            for q in 0..d {
                                if self.dist_b[b_lo + q] < best {
                                    q_mask |= 1u16 << q;
                                }
                            }
                        }
                    }

                    for p in 0..d {
                        let df = self.dist_f[f_lo + p];
                        if df >= best {
                            continue;
                        }
                        if use_q_mask {
                            m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| (q_mask & (1u16 << q)) != 0);
                        } else {
                            m.turns_from(arcs[p] ^ 1, &mut self.turns);
                        }
                        for (q, &t) in self.turns.iter().enumerate() {
                            if t.is_finite() {
                                let c = df + t;
                                if c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = p as u16;
                                }
                            }
                        }
                    }
                    if !loops.is_empty() {
                        for &le in loops {
                            let df = self.dist_f[f_lo + le.p as usize];
                            if df < best {
                                let c = df + le.w;
                                let q = le.q as usize;
                                if c < self.out_f[q] {
                                    self.out_f[q] = c;
                                    self.best_in_p[q] = le.p;
                                }
                            }
                        }
                    }

                    // Check meeting at common ancestor `x`.
                    let mut best_improved = false;
                    if can_meet {
                        let b_lo = self.nodes_b[b_id as usize].dist_off as usize;
                        for q in 0..d {
                            let of = self.out_f[q];
                            let db = self.dist_b[b_lo + q];
                            if of < best && db < best {
                                let total = of + db;
                                if total < best {
                                    best = total;
                                    meet = Some((x, self.best_in_p[q], q as u16));
                                    same_edge_de = None;
                                    best_improved = true;
                                }
                            }
                        }
                    }
                    if best_improved {
                        for slot in &mut self.nodes_f {
                            if slot.counted && slot.min_dist >= best {
                                slot.counted = false;
                                active_f -= 1;
                            }
                        }
                        for slot in &mut self.nodes_b {
                            if slot.counted && slot.min_dist >= best {
                                slot.counted = false;
                                active_b -= 1;
                            }
                        }
                    }

                    // Relax upward arcs `x -> y` only for entries that can beat `best`.
                    if up_lo < up_hi && self.out_f.iter().any(|&c| c < best) {
                        let arc_lo = h.up_first[x as usize] as usize;
                        let ups = h.up(x);
                        let lens = &tt.up_arc_len[arc_lo..arc_lo + ups.len()];
                        let up_weights = &*tt.up_weights;
                        let up_long = &*tt.up_long;
                        let mut e_idx = up_lo;
                        for (k, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                            if cnt_byte == 0 {
                                continue;
                            }
                            let arc_idx = (arc_lo + k) as u32;
                            let cnt = if up_long.is_empty() {
                                usize::from(cnt_byte)
                            } else {
                                arc_count(cnt_byte, arc_idx as usize, up_long)
                            };
                            let mut y_id_cache: Option<usize> = None;
                            for i in 0..cnt {
                                let idx = e_idx + i;
                                let (a, b) = if up_wide.is_empty() {
                                    let c = up_ports[idx];
                                    (usize::from(c >> 4), usize::from(c & 0x0F))
                                } else {
                                    let (a, b) = unpack_ports(up_ports[idx], idx, up_wide);
                                    (a as usize, b as usize)
                                };
                                let of = self.out_f[a];
                                if of >= best {
                                    continue;
                                }
                                let w_arc = up_weights[idx];
                                let cand = of + w_arc;
                                if cand >= best {
                                    continue;
                                }
                                let y_id = match y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let id = self.ensure_fwd_node(y, g.out_arcs(order[y as usize]).len());
                                        y_id_cache = Some(id);
                                        id
                                    }
                                };
                                let y_off = self.nodes_f[y_id].dist_off as usize;
                                if cand < self.dist_f[y_off + b] {
                                    self.dist_f[y_off + b] = cand;
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x,
                                        w: w_arc,
                                        from_in_port: self.best_in_p[a],
                                        from_out_port: a as u16,
                                    };
                                    let slot = &mut self.nodes_f[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_f += 1;
                                    }
                                }
                            }
                            e_idx += cnt;
                        }
                    }
                }
            }

            // Backward processing at `x`: compute `in_b`, relax downward arcs `y -> x`.
            if b_active && self.nodes_b[b_id as usize].min_dist < best {
                let dn_lo = tt.down_node_first[x as usize] as usize;
                let dn_hi = tt.down_node_first[x as usize + 1] as usize;
                if dn_lo < dn_hi {
                    let b_lo = self.nodes_b[b_id as usize].dist_off as usize;
                    self.in_b.clear();
                    self.in_b.resize(d, INF);
                    self.best_out_q.clear();
                    self.best_out_q.resize(d, 0);

                    let dn_ports = &*tt.down_ports;
                    let dn_wide = &*tt.down_wide;
                    let mut p_mask = 0u16;
                    let use_mask = d <= 16;
                    if use_mask {
                        if dn_wide.is_empty() {
                            for &code in &dn_ports[dn_lo..dn_hi] {
                                p_mask |= 1u16 << (code & 0x0F);
                            }
                        } else {
                            for (rel, &code) in dn_ports[dn_lo..dn_hi].iter().enumerate() {
                                let b = if code != WIDE_PORT {
                                    code & 0x0F
                                } else {
                                    unpack_ports(code, dn_lo + rel, dn_wide).1 as u8
                                };
                                p_mask |= 1u16 << b;
                            }
                        }
                    }
                    for p in 0..d {
                        if use_mask && (p_mask & (1u16 << p)) == 0 {
                            continue;
                        }
                        m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| self.dist_b[b_lo + q] < best);
                        let mut best_p = INF;
                        let mut best_q = 0u16;
                        for (q, &t) in self.turns.iter().enumerate() {
                            if t.is_finite() {
                                let c = t + self.dist_b[b_lo + q];
                                if c < best_p {
                                    best_p = c;
                                    best_q = q as u16;
                                }
                            }
                        }
                        self.in_b[p] = best_p;
                        self.best_out_q[p] = best_q;
                    }
                    if !loops.is_empty() {
                        for &le in loops {
                            let db = self.dist_b[b_lo + le.q as usize];
                            if db < best {
                                let c = le.w + db;
                                let p = le.p as usize;
                                if c < self.in_b[p] {
                                    self.in_b[p] = c;
                                    self.best_out_q[p] = le.q;
                                }
                            }
                        }
                    }

                    if self.in_b.iter().any(|&c| c < best) {
                        let arc_lo = h.up_first[x as usize] as usize;
                        let ups = h.up(x);
                        let lens = &tt.down_arc_len[arc_lo..arc_lo + ups.len()];
                        let dn_weights = &*tt.down_weights;
                        let dn_long = &*tt.down_long;
                        let mut e_idx = dn_lo;
                        for (k, (&y, &cnt_byte)) in ups.iter().zip(lens).enumerate() {
                            if cnt_byte == 0 {
                                continue;
                            }
                            let arc_idx = (arc_lo + k) as u32;
                            let cnt = if dn_long.is_empty() {
                                usize::from(cnt_byte)
                            } else {
                                arc_count(cnt_byte, arc_idx as usize, dn_long)
                            };
                            let mut y_id_cache: Option<usize> = None;
                            for i in 0..cnt {
                                let idx = e_idx + i;
                                let (a, b) = if dn_wide.is_empty() {
                                    let c = dn_ports[idx];
                                    (usize::from(c >> 4), usize::from(c & 0x0F))
                                } else {
                                    let (a, b) = unpack_ports(dn_ports[idx], idx, dn_wide);
                                    (a as usize, b as usize)
                                };
                                let ib = self.in_b[b];
                                if ib >= best {
                                    continue;
                                }
                                let w_arc = dn_weights[idx];
                                let cand = w_arc + ib;
                                if cand >= best {
                                    continue;
                                }
                                let y_id = match y_id_cache {
                                    Some(id) => id,
                                    None => {
                                        let id = self.ensure_bwd_node(y, g.out_arcs(order[y as usize]).len());
                                        y_id_cache = Some(id);
                                        id
                                    }
                                };
                                let y_off = self.nodes_b[y_id].dist_off as usize;
                                if cand < self.dist_b[y_off + a] {
                                    self.dist_b[y_off + a] = cand;
                                    self.parent_b[y_off + a] = BwdParent {
                                        to_rank: x,
                                        w: w_arc,
                                        to_in_port: b as u16,
                                        to_out_port: self.best_out_q[b],
                                    };
                                    let slot = &mut self.nodes_b[y_id];
                                    if cand < slot.min_dist {
                                        slot.min_dist = cand;
                                    }
                                    if !slot.counted {
                                        slot.counted = true;
                                        active_b += 1;
                                    }
                                }
                            }
                            e_idx += cnt;
                        }
                    }
                }
            }
        }

        drop(work);

        // Case 1: Single-stretch direct route won.
        if let Some(de) = same_edge_de {
            return QueryResult::Found(Found {
                weight: best,
                des: vec![de],
                sides: Vec::new(),
                same_edge: true,
                settled,
            });
        }

        // Case 2: No route exists on the public network.
        let Some((meet_rank, meet_in, meet_out)) = meet else {
            return QueryResult::NoRoute { settled };
        };

        // Reconstruct shortcut chain from `src` -> `meet` -> `dst`.
        self.fwd_chain.clear();
        let mut cur_r = meet_rank;
        let mut cur_in = meet_in;
        let start_de = loop {
            let id = self.slot_f.get(cur_r) as usize;
            let off = self.nodes_f[id].dist_off as usize;
            let p = self.parent_f[off + cur_in as usize];
            if p.from_rank == NONE {
                break if p.from_out_port == 0 { sf } else { sb };
            }
            self.fwd_chain.push(ShortcutStep {
                u: p.from_rank,
                v: cur_r,
                out_port: p.from_out_port,
                in_port: cur_in,
                w: p.w,
                turn_in_u: p.from_in_port,
                turn_out_v: 0,
            });
            cur_r = p.from_rank;
            cur_in = p.from_in_port;
        };
        self.fwd_chain.reverse();

        self.bwd_chain.clear();
        let mut cur_r = meet_rank;
        let mut cur_out = meet_out;
        let end_de = loop {
            let id = self.slot_b.get(cur_r) as usize;
            let off = self.nodes_b[id].dist_off as usize;
            let p = self.parent_b[off + cur_out as usize];
            if p.to_rank == NONE {
                break if p.to_in_port == 0 { tf } else { tb };
            }
            self.bwd_chain.push(ShortcutStep {
                u: cur_r,
                v: p.to_rank,
                out_port: cur_out,
                in_port: p.to_in_port,
                w: p.w,
                turn_in_u: 0,
                turn_out_v: p.to_out_port,
            });
            cur_r = p.to_rank;
            cur_out = p.to_out_port;
        };

        // Unpack all shortcuts and lower-loop turns iteratively on the heap
        // work stack (immune to stack overflow on tall elimination trees).
        let mut des = Vec::with_capacity(64);
        des.push(start_de);
        self.unpack.stack.clear();
        for step in &self.fwd_chain {
            self.unpack.stack.push(UnpackTask::TurnLoop {
                z: step.u,
                p: step.turn_in_u,
                q: step.out_port,
            });
            self.unpack.stack.push(UnpackTask::Shortcut {
                u: step.u,
                v: step.v,
                a: step.out_port,
                b: step.in_port,
                expected_w: step.w,
                upward: true,
            });
        }
        self.unpack.stack.push(UnpackTask::TurnLoop {
            z: meet_rank,
            p: meet_in,
            q: meet_out,
        });
        for step in &self.bwd_chain {
            self.unpack.stack.push(UnpackTask::Shortcut {
                u: step.u,
                v: step.v,
                a: step.out_port,
                b: step.in_port,
                expected_w: step.w,
                upward: false,
            });
            self.unpack.stack.push(UnpackTask::TurnLoop {
                z: step.v,
                p: step.in_port,
                q: step.turn_out_v,
            });
        }
        self.unpack.stack.reverse();

        let unpack_ok = run_unpack(tt, g, m, order, &mut self.unpack, None, &mut des);
        if unpack_ok.is_err() {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        }
        des.push(end_de);

        // Exact via-ban automaton verification in O(des.len()).
        if m.has_via_bans() && !passes_via_bans(g, m.is_car(), &des) {
            return QueryResult::Fallback {
                reason: Outcome::ViaBanFallback,
                settled,
            };
        }

        // Compute exact f32 route cost along `des` and verify structural & cost consistency.
        let Some(exact_weight) = verify_and_score(g, m, src, dst, &des, best) else {
            return QueryResult::Fallback {
                reason: Outcome::UnpackFallback,
                settled,
            };
        };

        QueryResult::Found(Found {
            weight: exact_weight,
            des,
            sides: Vec::new(),
            same_edge: false,
            settled,
        })
    }
}

/// Exact `O(des.len())` check against the bike or car via-ban automaton.
#[inline]
pub fn passes_via_bans(g: &Graph, is_car: bool, des: &[u32]) -> bool {
    if des.len() < 2 {
        return true;
    }
    let via = g.via_tables(is_car);
    let mut state = des[0];
    for &next_de in &des[1..] {
        let next = via.next_state::<true>(state, next_de);
        if next == NONE {
            return false;
        }
        state = next;
    }
    true
}

/// Recomputes exact `f32` route cost matching `Search::route` and verifies every
/// edge, junction continuity, turn cost, and `f64` agreement with `cch_cost`.
/// When `MEASURE` is true, also accumulates exact `(distance_m, duration_s)`
/// matching `Tree::to_point` (plus `car_turn_seconds` for car profiles).
fn verify_and_score_inner<const MEASURE: bool>(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, des: &[u32], cch_cost: f32) -> Option<(f32, f64, f64)> {
    if des.len() < 2 || des[0] >> 1 != src.edge || *des.last()? >> 1 != dst.edge {
        return None;
    }
    let w0 = public_weight(g, m, des[0]);
    if !w0.is_finite() {
        return None;
    }
    let s0 = if des[0] & 1 == 0 { 1.0 - src.frac } else { src.frac };
    let p0 = portion(w0, s0);
    let mut acc = p0;
    let mut acc_f64 = f64::from(p0);
    let mut dist = if MEASURE { portion(g.edge_len[(des[0] >> 1) as usize], s0) } else { 0.0 };
    let mut secs = if MEASURE { portion(m.seconds(des[0]), s0) } else { 0.0 };
    let is_car = MEASURE && m.is_car();
    let last_idx = des.len() - 1;
    for i in 0..last_idx {
        let prev = des[i];
        let next = des[i + 1];
        if g.head(prev) != g.tail(next) {
            return None;
        }
        let t = m.turn(prev, next);
        let w = public_weight(g, m, next);
        if !t.is_finite() || !w.is_finite() {
            return None;
        }
        if is_car {
            secs += m.car_turn_seconds(prev, next);
        }
        if i + 1 == last_idx {
            let sk = if next & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
            let pk = portion(w, sk);
            acc = acc + t + pk;
            acc_f64 += f64::from(t) + f64::from(pk);
            if MEASURE {
                dist += portion(g.edge_len[(next >> 1) as usize], sk);
                secs += portion(m.seconds(next), sk);
            }
        } else {
            acc = acc + t + w;
            acc_f64 += f64::from(t) + f64::from(w);
            if MEASURE {
                dist += g.edge_len[(next >> 1) as usize];
                secs += m.seconds(next);
            }
        }
    }
    if !acc.is_finite() || !acc_f64.is_finite() {
        return None;
    }
    let tol = (f64::from(cch_cost.abs()) * 1e-4).max(1e-3);
    if (acc_f64 - f64::from(cch_cost)).abs() > tol {
        return None;
    }
    Some((acc, f64::from(dist), f64::from(secs)))
}

pub(crate) fn verify_score_and_measure(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, des: &[u32], cch_cost: f32) -> Option<(f32, f64, f64)> {
    verify_and_score_inner::<true>(g, m, src, dst, des, cch_cost)
}

/// Recomputes exact `f32` route cost matching `Search::route` and verifies every
/// edge, junction continuity, turn cost, and agreement with the CCH cost `cch_cost`.
fn verify_and_score(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, des: &[u32], cch_cost: f32) -> Option<f32> {
    verify_and_score_inner::<false>(g, m, src, dst, des, cch_cost).map(|(cost, _, _)| cost)
}

/// Evaluates `T^*_z[p, q]` for a single `(p, q)` pair at rank `z`.
#[inline]
fn closed_turn_entry(tt: &TurnTable, g: &Graph, m: &Metric, z: u32, node_z: u32, p: u16, q: u16) -> f32 {
    let arcs = g.out_arcs(node_z);
    let mut best = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if tt.has_loop(z) {
        for &le in tt.loops_at(z) {
            if le.p == p && le.q == q && le.w < best {
                best = le.w;
            }
        }
    }
    best
}

/// Maximum `u32` edge IDs held in [`UnpackCache::arena`] (4 MiB).
const MAX_CACHE_ARENA: usize = 1_048_576;
/// Maximum cached shortcut keys in [`UnpackCache::index`].
const MAX_CACHE_ENTRIES: usize = 32_768;
/// Shortest unpacked slice worth caching (skips 1-edge direct leaves and tiny splits).
const MIN_CACHE_SLICE: usize = 4;
/// Longest unpacked slice cached (avoids superlinear `O(L * D)` arena blow-up).
const MAX_CACHE_SLICE: usize = 4096;
/// Hard cap on the explicit iterative unpacking work stack (handles > 80k-deep
/// elimination trees on the heap without overflowing thread stacks).
const MAX_UNPACK_STACK: usize = 262_144;

/// Bounded per-query cache mapping `(u, v, a, b)` shortcuts to their unpacked
/// directed edge slices in `arena`, amortizing repeated top-separator unpacking
/// across `1 × N` and `M × N` matrix targets (#276).
#[derive(Default)]
pub(crate) struct UnpackCache {
    index: std::collections::HashMap<(u32, u32, u16, u16), (u32, u32)>,
    arena: Vec<u32>,
    scratch: UnpackScratch,
}

impl UnpackCache {
    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.arena.clear();
        self.scratch.stack.clear();
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get(&self, key: (u32, u32, u16, u16)) -> Option<&[u32]> {
        cache_get(&self.index, &self.arena, key)
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, key: (u32, u32, u16, u16), added: &[u32]) {
        cache_insert(&mut self.index, &mut self.arena, key, added);
    }

    pub(crate) fn bytes(&self) -> usize {
        self.index.capacity() * std::mem::size_of::<((u32, u32, u16, u16), (u32, u32))>() + self.arena.capacity() * 4 + self.scratch.bytes()
    }
}

struct CacheRef<'a> {
    index: &'a mut std::collections::HashMap<(u32, u32, u16, u16), (u32, u32)>,
    arena: &'a mut Vec<u32>,
}

#[inline]
fn cache_get<'a>(index: &std::collections::HashMap<(u32, u32, u16, u16), (u32, u32)>, arena: &'a [u32], key: (u32, u32, u16, u16)) -> Option<&'a [u32]> {
    let &(off, len) = index.get(&key)?;
    let start = off as usize;
    let end = start + len as usize;
    Some(&arena[start..end])
}

#[inline]
fn cache_insert(index: &mut std::collections::HashMap<(u32, u32, u16, u16), (u32, u32)>, arena: &mut Vec<u32>, key: (u32, u32, u16, u16), added: &[u32]) {
    let len = added.len();
    if !(MIN_CACHE_SLICE..=MAX_CACHE_SLICE).contains(&len) {
        return;
    }
    if index.len() >= MAX_CACHE_ENTRIES || index.contains_key(&key) {
        return;
    }
    let Some(new_len) = arena.len().checked_add(len) else {
        return;
    };
    if new_len > MAX_CACHE_ARENA {
        return;
    }
    let off = arena.len() as u32;
    arena.extend_from_slice(added);
    index.insert(key, (off, len as u32));
}

/// Runs the iterative heap-backed unpacker until `sc.stack` drains, enforcing
/// strict witness cost upper bounds and safety caps without OS recursion.
fn run_unpack(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    sc: &mut UnpackScratch,
    mut cache: Option<CacheRef<'_>>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let max_edges = g.n_edges().saturating_mul(4).clamp(4096, 1_000_000);
    let max_steps = max_edges.saturating_mul(8).min(8_000_000);
    let mut steps = 0usize;

    while let Some(task) = sc.stack.pop() {
        steps += 1;
        if steps > max_steps || out.len() > max_edges || sc.stack.len() > MAX_UNPACK_STACK {
            return Err(());
        }
        match task {
            UnpackTask::EmitEdge(de) => {
                if out.len() >= max_edges {
                    return Err(());
                }
                out.push(de);
            }
            UnpackTask::FinishCache { key, start_len } => {
                if let Some(c) = cache.as_mut() {
                    cache_insert(c.index, c.arena, key, &out[start_len..]);
                }
            }
            UnpackTask::Shortcut {
                u,
                v,
                a,
                b,
                expected_w,
                upward,
            } => {
                if let Some(c) = cache.as_ref()
                    && let Some(slice) = cache_get(c.index, c.arena, (u, v, a, b))
                {
                    if out.len().saturating_add(slice.len()) > max_edges {
                        return Err(());
                    }
                    out.extend_from_slice(slice);
                    continue;
                }
                step_unpack_shortcut(tt, g, m, order, u, v, a, b, expected_w, upward, cache.is_some(), max_edges, sc, out)?;
            }
            UnpackTask::TurnLoop { z, p, q } => step_unpack_turn_loop(tt, g, m, order, z, p, q, sc)?,
        }
    }
    Ok(())
}

/// One non-recursive step unpacking shortcut `W_{u -> v}[a, b]` (with stored
/// cost `expected_w`) into either a direct edge or lower-triangle subtasks.
/// Enforces `best_cost <= bound_w` so missing witnesses never silently select
/// a suboptimal path or poison `UnpackCache`.
#[allow(clippy::too_many_arguments)]
fn step_unpack_shortcut(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    u: u32,
    v: u32,
    a: u16,
    b: u16,
    expected_w: f32,
    upward: bool,
    with_cache: bool,
    max_edges: usize,
    sc: &mut UnpackScratch,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    if !expected_w.is_finite() || expected_w < 0.0 {
        return Err(());
    }
    let start_len = out.len();
    let lo = if upward { u } else { v };
    let hi = if upward { v } else { u };
    let bound_w = f64::from(expected_w) * (1.0 + 1e-5) + 1e-5;
    let target_thresh = (f64::from(expected_w) + 2.0 * f64::from(expected_w.abs() * f32::EPSILON).max(1e-7)).min(bound_w);

    let u_node = order[u as usize];
    let v_node = order[v as usize];
    let first_de = g.out_arcs(u_node)[a as usize];
    let last_de = g.out_arcs(v_node)[b as usize] ^ 1;

    enum Choice {
        None,
        Direct(u32),
        Split { z: u32, p_z: u16, q_z: u16, w1: f32, w2: f32 },
    }

    let mut best_cost = f64::INFINITY;
    let mut choice = Choice::None;

    if first_de == last_de {
        let w = public_weight(g, m, first_de);
        if w.is_finite() {
            let wf = f64::from(w);
            if wf <= bound_w {
                best_cost = wf;
                choice = Choice::Direct(first_de);
                if best_cost <= target_thresh {
                    if out.len() >= max_edges {
                        return Err(());
                    }
                    out.push(first_de);
                    return Ok(());
                }
            }
        }
    }

    // Scan common lower neighbors `z < lo` in descending rank order (high-rank
    // separator witnesses are near the top of `down.into(lo)`).
    let h = &*tt.topology;
    let down = &*tt.down;
    let d_lo = down.first[lo as usize] as usize;
    let d_hi = down.first[lo as usize + 1] as usize;

    'scan: for di in (d_lo..d_hi).rev() {
        let z = down.head[di];
        if z >= lo {
            continue;
        }
        let z_lo = down.arc[di];
        if upward {
            if tt.down_arc_len[z_lo as usize] == 0 {
                continue;
            }
        } else if tt.up_arc_len[z_lo as usize] == 0 {
            continue;
        }
        let z_end = h.up_first[z as usize + 1] as usize;
        let tail = &h.up_head[z_lo as usize + 1..z_end];
        let Ok(rel) = tail.binary_search(&hi) else {
            continue;
        };
        let z_hi = z_lo + 1 + rel as u32;
        if upward {
            if tt.up_arc_len[z_hi as usize] == 0 {
                continue;
            }
        } else if tt.down_arc_len[z_hi as usize] == 0 {
            continue;
        }

        let (z_u_arc, z_v_arc) = if upward { (z_lo, z_hi) } else { (z_hi, z_lo) };
        sc.left.clear();
        for e in tt.arc_entries(z, z_u_arc, false) {
            if e.a == a && f64::from(e.w) <= bound_w {
                sc.left.push((e.b, e.w));
            }
        }
        if sc.left.is_empty() {
            continue;
        }
        sc.right.clear();
        for e in tt.arc_entries(z, z_v_arc, true) {
            if e.b == b && f64::from(e.w) <= bound_w {
                sc.right.push((e.a, e.w));
            }
        }
        if sc.right.is_empty() {
            continue;
        }

        let node_z = order[z as usize];
        for &(p_z, w1) in &sc.left {
            for &(q_z, w2) in &sc.right {
                let sum_w = f64::from(w1) + f64::from(w2);
                // Turns are nonnegative, so any witness must satisfy `w1 + w2 <= bound_w`.
                if sum_w > bound_w || sum_w >= best_cost {
                    continue;
                }
                let t = closed_turn_entry(tt, g, m, z, node_z, p_z, q_z);
                if !t.is_finite() {
                    continue;
                }
                let cand = sum_w + f64::from(t);
                if cand < best_cost && cand <= bound_w {
                    best_cost = cand;
                    choice = Choice::Split { z, p_z, q_z, w1, w2 };
                    if best_cost <= target_thresh {
                        break 'scan;
                    }
                }
            }
        }
    }

    if !best_cost.is_finite() || best_cost > bound_w {
        return Err(());
    }

    match choice {
        Choice::Direct(de) => {
            if out.len() >= max_edges {
                return Err(());
            }
            out.push(de);
            Ok(())
        }
        Choice::Split { z, p_z, q_z, w1, w2 } => {
            // Push in reverse execution order: (u -> z), loop(z), (z -> v),
            // with `FinishCache` running only after all 3 children succeed.
            if with_cache {
                sc.stack.push(UnpackTask::FinishCache { key: (u, v, a, b), start_len });
            }
            sc.stack.push(UnpackTask::Shortcut {
                u: z,
                v,
                a: q_z,
                b,
                expected_w: w2,
                upward: true,
            });
            sc.stack.push(UnpackTask::TurnLoop { z, p: p_z, q: q_z });
            sc.stack.push(UnpackTask::Shortcut {
                u,
                v: z,
                a,
                b: p_z,
                expected_w: w1,
                upward: false,
            });
            Ok(())
        }
        Choice::None => Err(()),
    }
}

/// One non-recursive step unpacking lower-loop excursion(s) inside `T^*_z[p, q]`
/// when a loop through lower-ranked junctions or a self-loop stretch strictly
/// beats the direct turn. Enforces `dist[goal] <= target_w * (1 + 1e-5) + 1e-5`.
#[allow(clippy::too_many_arguments)]
fn step_unpack_turn_loop(tt: &TurnTable, g: &Graph, m: &Metric, order: &[u32], z: u32, p: u16, q: u16, sc: &mut UnpackScratch) -> Result<(), ()> {
    if !tt.has_loop(z) {
        return Ok(());
    }
    let Some(LoopEntry { w: target_w, .. }) = tt.loops_at(z).iter().copied().find(|le| le.p == p && le.q == q) else {
        return Ok(());
    };
    if !target_w.is_finite() || target_w < 0.0 {
        return Err(());
    }
    let node_z = order[z as usize];
    let arcs = g.out_arcs(node_z);
    let d = arcs.len();
    let raw_direct = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if raw_direct.is_finite() && f64::from(raw_direct) <= f64::from(target_w) {
        return Ok(());
    }

    sc.loop_t_raw.clear();
    sc.loop_t_raw.resize(d * d, f64::INFINITY);
    for (pi, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !public_weight(g, m, in_de).is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, &mut sc.loop_turns, |_, out_de| public_weight(g, m, out_de).is_finite());
        for (qi, &t) in sc.loop_turns.iter().enumerate() {
            if t.is_finite() {
                sc.loop_t_raw[pi * d + qi] = f64::from(t);
            }
        }
    }

    sc.loop_cost.clear();
    sc.loop_cost.resize(d * d, f64::INFINITY);
    sc.loop_wit.clear();
    sc.loop_wit.resize(d * d, LoopWitness::None);

    for (qi, &de) in arcs.iter().enumerate() {
        if g.head(de) == node_z {
            let w = public_weight(g, m, de);
            if w.is_finite()
                && let Some(pi) = arcs.iter().position(|&other| other == de ^ 1)
            {
                let idx = qi * d + pi;
                if f64::from(w) < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = f64::from(w);
                    sc.loop_wit[idx] = LoopWitness::SelfLoop(de);
                }
            }
        }
    }

    let down = &*tt.down;
    for (w, wz_arc) in down.into(z) {
        if w >= z || tt.down_arc_len[wz_arc as usize] == 0 || tt.up_arc_len[wz_arc as usize] == 0 {
            continue;
        }
        let node_w = order[w as usize];
        sc.loop_down_entries.clear();
        sc.loop_down_entries.extend(tt.arc_entries(w, wz_arc, false));
        sc.loop_up_entries.clear();
        sc.loop_up_entries.extend(tt.arc_entries(w, wz_arc, true));
        for &e1 in &sc.loop_down_entries {
            for &e2 in &sc.loop_up_entries {
                let t = closed_turn_entry(tt, g, m, w, node_w, e1.b, e2.a);
                if !t.is_finite() {
                    continue;
                }
                let cand = f64::from(e1.w) + f64::from(t) + f64::from(e2.w);
                let idx = e1.a as usize * d + e2.b as usize;
                if cand < sc.loop_cost[idx] {
                    sc.loop_cost[idx] = cand;
                    sc.loop_wit[idx] = LoopWitness::Excursion {
                        w,
                        p_w: e1.b,
                        q_w: e2.a,
                        w1: e1.w,
                        w2: e2.w,
                    };
                }
            }
        }
    }

    let nv = 2 * d;
    sc.loop_dist.clear();
    sc.loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
    sc.loop_prev.clear();
    sc.loop_prev.resize(nv, usize::MAX);
    sc.loop_visited.clear();
    sc.loop_visited.resize(nv, false);
    sc.loop_dist[p as usize] = (0.0, 0);
    let goal = d + q as usize;

    for _ in 0..nv {
        let mut best_u = usize::MAX;
        let mut best_d = (f64::INFINITY, u32::MAX);
        for u in 0..nv {
            if !sc.loop_visited[u] && (sc.loop_dist[u].0 < best_d.0 || (sc.loop_dist[u].0 == best_d.0 && sc.loop_dist[u].1 < best_d.1)) {
                best_d = sc.loop_dist[u];
                best_u = u;
            }
        }
        if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
            break;
        }
        sc.loop_visited[best_u] = true;
        if best_u < d {
            let row = &sc.loop_t_raw[best_u * d..(best_u + 1) * d];
            for (qi, &t) in row.iter().enumerate() {
                if !t.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + t, best_d.1 + 1);
                let dst_v = d + qi;
                if cand.0 < sc.loop_dist[dst_v].0 || (cand.0 == sc.loop_dist[dst_v].0 && cand.1 < sc.loop_dist[dst_v].1) {
                    sc.loop_dist[dst_v] = cand;
                    sc.loop_prev[dst_v] = best_u;
                }
            }
        } else {
            let qi = best_u - d;
            let row = &sc.loop_cost[qi * d..(qi + 1) * d];
            for (pi, &l) in row.iter().enumerate() {
                if !l.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + l, best_d.1 + 1);
                if cand.0 < sc.loop_dist[pi].0 || (cand.0 == sc.loop_dist[pi].0 && cand.1 < sc.loop_dist[pi].1) {
                    sc.loop_dist[pi] = cand;
                    sc.loop_prev[pi] = best_u;
                }
            }
        }
    }

    let bound_w = f64::from(target_w) * (1.0 + 1e-5) + 1e-5;
    if !sc.loop_dist[goal].0.is_finite() || sc.loop_dist[goal].0 > bound_w {
        return Err(());
    }

    sc.loop_path.clear();
    let mut cur = goal;
    while cur != p as usize {
        sc.loop_path.push(cur);
        cur = sc.loop_prev[cur];
        if cur == usize::MAX || sc.loop_path.len() > nv {
            return Err(());
        }
    }
    sc.loop_path.push(p as usize);
    sc.loop_path.reverse();

    for win in sc.loop_path.windows(2).rev() {
        if win[0] >= d && win[1] < d {
            let qi = (win[0] - d) as u16;
            let pi = win[1] as u16;
            match sc.loop_wit[qi as usize * d + pi as usize] {
                LoopWitness::SelfLoop(de) => sc.stack.push(UnpackTask::EmitEdge(de)),
                LoopWitness::Excursion { w, p_w, q_w, w1, w2 } => {
                    // Push in reverse execution order: (z -> w), loop(w), (w -> z).
                    sc.stack.push(UnpackTask::Shortcut {
                        u: w,
                        v: z,
                        a: q_w,
                        b: pi,
                        expected_w: w2,
                        upward: true,
                    });
                    sc.stack.push(UnpackTask::TurnLoop { z: w, p: p_w, q: q_w });
                    sc.stack.push(UnpackTask::Shortcut {
                        u: z,
                        v: w,
                        a: qi,
                        b: p_w,
                        expected_w: w1,
                        upward: false,
                    });
                }
                LoopWitness::None => return Err(()),
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn unpack_shortcut_with_cache(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    u: u32,
    v: u32,
    a: u16,
    b: u16,
    expected_w: f32,
    upward: bool,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let initial = UnpackTask::Shortcut {
        u,
        v,
        a,
        b,
        expected_w,
        upward,
    };
    match cache {
        Some(c) => {
            c.scratch.stack.clear();
            c.scratch.stack.push(initial);
            run_unpack(
                tt,
                g,
                m,
                order,
                &mut c.scratch,
                Some(CacheRef {
                    index: &mut c.index,
                    arena: &mut c.arena,
                }),
                out,
            )
        }
        None => {
            let mut sc = UnpackScratch::default();
            sc.stack.push(initial);
            run_unpack(tt, g, m, order, &mut sc, None, out)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn unpack_turn_loop_with_cache(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    z: u32,
    p: u16,
    q: u16,
    cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    let initial = UnpackTask::TurnLoop { z, p, q };
    match cache {
        Some(c) => {
            c.scratch.stack.clear();
            c.scratch.stack.push(initial);
            run_unpack(
                tt,
                g,
                m,
                order,
                &mut c.scratch,
                Some(CacheRef {
                    index: &mut c.index,
                    arena: &mut c.arena,
                }),
                out,
            )
        }
        None => {
            let mut sc = UnpackScratch::default();
            sc.stack.push(initial);
            run_unpack(tt, g, m, order, &mut sc, None, out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{Metric, Params};
    use crate::hierarchy::{Junctions, junction_hierarchy, turn_table};
    use crate::test_support::{Network, at};
    use std::sync::{Arc, OnceLock};

    #[test]
    fn rank_map_reuse_growth_clear_and_trim() {
        let mut map = RankMap::default();
        assert_eq!(map.bytes(), 0);
        assert_eq!(map.get(42), NONE);

        // First insert allocates compact 4096-slot table (32 KiB).
        map.insert(7, 100);
        assert_eq!(map.entries.len(), RANK_MAP_INITIAL_CAP);
        assert_eq!(map.get(7), 100);
        assert_eq!(map.get(8), NONE);

        // Update existing key without duplicating touched entries.
        map.insert(7, 200);
        assert_eq!(map.get(7), 200);
        assert_eq!(map.touched.len(), 1);

        // Clear and verify reuse without reallocation.
        let ptr_before = map.entries.as_ptr();
        map.clear();
        assert_eq!(map.get(7), NONE);
        assert_eq!(map.entries.as_ptr(), ptr_before);

        // Grow past 50% load factor (> 2048 entries) with scattered ranks.
        let count = 5000u32;
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            map.insert(rank, i);
        }
        assert!(map.entries.len() > RANK_MAP_INITIAL_CAP);
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            assert_eq!(map.get(rank), i);
        }
        assert_eq!(map.get(0), NONE);

        // Clear removes every inserted key (zero probe leaks).
        map.clear();
        for i in 0..count {
            let rank = i.wrapping_mul(7919) + 3;
            assert_eq!(map.get(rank), NONE);
        }

        // Trim shrinks oversized table back to RANK_MAP_INITIAL_CAP.
        map.trim();
        assert_eq!(map.entries.len(), RANK_MAP_INITIAL_CAP);
        assert!(map.bytes() <= 64 * 1024);
    }

    #[test]
    fn unpack_cache_enforces_bounds_and_slice_limits() {
        let mut cache = UnpackCache::default();
        // Slices shorter than MIN_CACHE_SLICE or longer than MAX_CACHE_SLICE are rejected.
        cache.insert((0, 1, 0, 0), &[10]);
        cache.insert((0, 2, 0, 0), &[10, 11, 12]);
        assert!(cache.get((0, 1, 0, 0)).is_none());
        assert!(cache.get((0, 2, 0, 0)).is_none());
        let huge = vec![7u32; MAX_CACHE_SLICE + 1];
        cache.insert((0, 3, 0, 0), &huge);
        assert!(cache.get((0, 3, 0, 0)).is_none());
        assert_eq!(cache.arena.len(), 0);

        // Valid slice is cached and returned verbatim.
        cache.insert((1, 2, 0, 1), &[1, 2, 3, 4]);
        assert_eq!(cache.get((1, 2, 0, 1)), Some(&[1, 2, 3, 4][..]));

        // Duplicate key does not duplicate arena storage.
        let arena_before = cache.arena.len();
        cache.insert((1, 2, 0, 1), &[9, 9, 9, 9]);
        assert_eq!(cache.arena.len(), arena_before);
        assert_eq!(cache.get((1, 2, 0, 1)), Some(&[1, 2, 3, 4][..]));

        // Arena cap prevents OOM growth.
        let chunk = vec![42u32; 512];
        for k in 0..40_000u32 {
            cache.insert((k, k + 1, 0, 0), &chunk);
        }
        assert!(cache.arena.len() <= MAX_CACHE_ARENA);
        assert!(cache.index.len() <= MAX_CACHE_ENTRIES);

        // Entry cap enforced independently of arena cap.
        cache.clear();
        let tiny = [1u32, 2, 3, 4];
        for k in 0..(MAX_CACHE_ENTRIES as u32 + 100) {
            cache.insert((k, k + 1, 0, 0), &tiny);
        }
        assert_eq!(cache.index.len(), MAX_CACHE_ENTRIES);
        assert!(cache.arena.len() <= MAX_CACHE_ARENA);

        cache.reset();
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn rejected_witness_does_not_poison_unpack_cache_and_tolerance_is_tight() {
        // 8-node chain: 0 - 1 - 2 - 3 - 4 - 5 - 6 - 7, where nodes 1 and 6 have
        // degree 2 (finite straight-through turns) and sit at the top of the order.
        let nodes: Vec<[i32; 2]> = (0..8).map(|i| [i * 1000, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..7u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = vec![0, 7, 2, 3, 4, 5, 1, 6];
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, true, &|| false).unwrap();
        let tt = TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c);
        let m = Metric::lazy(&g, p);

        let r1 = h.rank[1];
        let r6 = h.rank[6];
        let arc_idx = h.up_first[r1 as usize] + h.up(r1).iter().position(|&y| y == r6).unwrap() as u32;
        let entry = tt.arc_entries(r1, arc_idx, true).next().unwrap();

        let mut cache = UnpackCache::default();
        let mut out = Vec::new();
        // Passing a too-small expected weight must fail and leave the cache clean.
        assert!(
            unpack_shortcut_with_cache(
                &tt,
                &g,
                &m,
                tt.order(),
                r1,
                r6,
                entry.a,
                entry.b,
                entry.w * 0.5,
                true,
                Some(&mut cache),
                &mut out
            )
            .is_err()
        );
        assert!(cache.get((r1, r6, entry.a, entry.b)).is_none(), "failed unpack must not poison cache");

        // Now unpacking with the true stored weight succeeds and populates cache.
        out.clear();
        unpack_shortcut_with_cache(&tt, &g, &m, tt.order(), r1, r6, entry.a, entry.b, entry.w, true, Some(&mut cache), &mut out).unwrap();
        assert_eq!(out, vec![2, 4, 6, 8, 10]);
        assert_eq!(cache.get((r1, r6, entry.a, entry.b)), Some(&[2, 4, 6, 8, 10][..]));

        // Verify tightened tolerance in `verify_score_and_measure`: 0.05% error is rejected.
        let src = at(&g, 1, 0.25);
        let dst = at(&g, 5, 0.75);
        assert!(verify_score_and_measure(&g, &m, &src, &dst, &out, 0.0).is_none());
        let mut astar = crate::search::Search::new(&g);
        let found = astar.route(&g, &m, &src, &dst).unwrap();
        assert!(verify_score_and_measure(&g, &m, &src, &dst, &out, found.weight).is_some());
        assert!(
            verify_score_and_measure(&g, &m, &src, &dst, &out, found.weight * 1.0005).is_none(),
            "0.05% cost error must be rejected by tightened 1e-4 verification tolerance"
        );
    }

    #[test]
    fn iterative_unpack_handles_deep_5500_level_chain_on_small_thread_stack() {
        // Comb elimination order on a 5,502-node chain (degree-2 endpoints 1 and
        // 5,500 at top rank) produces a 5,498-level deep shortcut tree that would
        // overflow a 2 MiB OS thread stack if recursive.
        const N: usize = 5_502;
        let nodes: Vec<[i32; 2]> = (0..N).map(|i| [i as i32 * 50, 0]).collect();
        let mut net = Network::new(&nodes);
        for i in 0..(N - 1) as u32 {
            net.edge(i, i + 1);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let mut order: Vec<u32> = Vec::with_capacity(N);
        order.push(0);
        order.push((N - 1) as u32);
        order.extend(2..(N - 2) as u32);
        order.push(1);
        order.push((N - 2) as u32);
        let h = Arc::new(junction_hierarchy(&j, &order).unwrap());
        let down = Arc::new(h.down());
        let p = Params::builtin("direct", None).unwrap();
        let prof = turn_table::Profile::of(&g, "direct", &p).unwrap();
        let c = turn_table::customize_with(&g, &h, &down, &prof, false, &|| false).unwrap();
        let tt = Arc::new(TurnTable::from_customized(h.clone(), down, Arc::new(OnceLock::new()), c));
        let g = Arc::new(g);

        let r_start = h.rank[1];
        let r_end = h.rank[N - 2];
        let arc_idx = h.up_first[r_start as usize] + h.up(r_start).iter().position(|&y| y == r_end).unwrap() as u32;
        let entry = tt.arc_entries(r_start, arc_idx, true).next().unwrap();

        let tt_t = tt.clone();
        let g_t = g.clone();
        let handle = std::thread::Builder::new()
            .name("deep-unpack-1mb".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let m = Metric::lazy(&g_t, Params::builtin("direct", None).unwrap());
                let mut cache = UnpackCache::default();
                let mut out = Vec::new();
                unpack_shortcut_with_cache(
                    &tt_t,
                    &g_t,
                    &m,
                    tt_t.order(),
                    r_start,
                    r_end,
                    entry.a,
                    entry.b,
                    entry.w,
                    true,
                    Some(&mut cache),
                    &mut out,
                )
                .unwrap();
                assert_eq!(out.len(), N - 3);
                for (i, &de) in out.iter().enumerate() {
                    assert_eq!(de, ((i + 1) as u32) * 2);
                }
                assert!(cache.arena.len() <= MAX_CACHE_ARENA);
                assert!(cache.index.len() <= MAX_CACHE_ENTRIES);
            })
            .unwrap();
        handle.join().unwrap();
    }
}
