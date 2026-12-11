//! Direct Turn-Table CCH elimination-tree bidirectional query, zero-overhead
//! lower-triangle witness unpacking, and exact via-ban verification (#273).

use super::{LoopEntry, TurnTable, arc_count, public_weight, unpack_ports};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::search::{Found, MAX_BYTES_KEPT, Pages, SearchControl, SearchStopped, Snap, portion};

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
    /// Caller must fall back to A* (with reason).
    Fallback(Outcome),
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
    rank: u32,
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

/// Reusable scratch space for Turn-Table CCH queries (lives inside `Search`).
pub struct Query {
    /// Maps rank -> index in `nodes_f` (`NONE` when untouched).
    slot_f: Pages<u32>,
    /// Maps rank -> index in `nodes_b` (`NONE` when untouched).
    slot_b: Pages<u32>,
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
}

impl Default for Query {
    fn default() -> Self {
        Self {
            slot_f: Pages::new(0, NONE),
            slot_b: Pages::new(0, NONE),
            nodes_f: Vec::new(),
            nodes_b: Vec::new(),
            dist_f: Vec::new(),
            parent_f: Vec::new(),
            dist_b: Vec::new(),
            parent_b: Vec::new(),
            out_f: Vec::new(),
            best_in_p: Vec::new(),
            in_b: Vec::new(),
            best_out_q: Vec::new(),
            turns: Vec::new(),
            fwd_chain: Vec::new(),
            bwd_chain: Vec::new(),
        }
    }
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
    }

    pub fn trim(&mut self) {
        if self.bytes() > MAX_BYTES_KEPT {
            *self = Self::default();
        }
    }

    fn reset(&mut self, n: usize) {
        self.slot_f.ensure(n);
        self.slot_b.ensure(n);
        if self.slot_f.bytes() + self.slot_b.bytes() > MAX_BYTES_KEPT {
            self.slot_f.release();
            self.slot_b.release();
        } else {
            for s in &self.nodes_f {
                self.slot_f.set(s.rank, NONE);
            }
            for s in &self.nodes_b {
                self.slot_b.set(s.rank, NONE);
            }
        }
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
        self.slot_f.set(r, id as u32);
        self.nodes_f.push(NodeSlot {
            rank: r,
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
        self.slot_b.set(r, id as u32);
        self.nodes_b.push(NodeSlot {
            rank: r,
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
        let n = h.n_states();
        let order = tt.order();
        self.reset(n);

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
                    let use_q_mask = d <= 16 && up_wide.is_empty();
                    if use_q_mask {
                        for &code in &up_ports[up_lo..up_hi] {
                            q_mask |= 1u16 << (code >> 4);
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
                    let use_mask = d <= 16 && dn_wide.is_empty();
                    if use_mask {
                        for &code in &dn_ports[dn_lo..dn_hi] {
                            p_mask |= 1u16 << (code & 0x0F);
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

        // Unpack all shortcuts and lower-loop turns into original directed edges.
        let mut des = Vec::with_capacity(64);
        des.push(start_de);
        let unpack_ok = (|| -> Result<(), ()> {
            for step in &self.fwd_chain {
                unpack_turn_loop(tt, g, m, order, step.u, step.turn_in_u, step.out_port, &mut des)?;
                unpack_shortcut(tt, g, m, order, step.u, step.v, step.out_port, step.in_port, step.w, true, &mut des)?;
            }
            unpack_turn_loop(tt, g, m, order, meet_rank, meet_in, meet_out, &mut des)?;
            for step in &self.bwd_chain {
                unpack_shortcut(tt, g, m, order, step.u, step.v, step.out_port, step.in_port, step.w, false, &mut des)?;
                unpack_turn_loop(tt, g, m, order, step.v, step.in_port, step.turn_out_v, &mut des)?;
            }
            des.push(end_de);
            Ok(())
        })();

        if unpack_ok.is_err() {
            return QueryResult::Fallback(Outcome::UnpackFallback);
        }

        // Exact via-ban automaton verification in O(des.len()).
        if m.has_via_bans() && !passes_via_bans(g, m.is_car(), &des) {
            return QueryResult::Fallback(Outcome::ViaBanFallback);
        }

        // Compute exact f32 route cost along `des` and verify structural & cost consistency.
        let Some(exact_weight) = verify_and_score(g, m, src, dst, &des, best) else {
            return QueryResult::Fallback(Outcome::UnpackFallback);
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
/// edge, junction continuity, turn cost, and agreement with the CCH cost `cch_cost`.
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
    let mut acc = portion(w0, s0);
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
            acc = acc + t + portion(w, sk);
            if MEASURE {
                dist += portion(g.edge_len[(next >> 1) as usize], sk);
                secs += portion(m.seconds(next), sk);
            }
        } else {
            acc = acc + t + w;
            if MEASURE {
                dist += g.edge_len[(next >> 1) as usize];
                secs += m.seconds(next);
            }
        }
    }
    if !acc.is_finite() {
        return None;
    }
    let tol = (cch_cost.abs() * 1e-3).max(1e-2);
    if (acc - cch_cost).abs() > tol {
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

/// Per-query cache mapping `(u, v, a, b)` shortcuts to their unpacked directed
/// edge slices in `arena`, amortizing repeated top-separator unpacking across
/// `1 × N` and `M × N` matrix targets (#276).
#[derive(Default)]
pub(crate) struct UnpackCache {
    index: std::collections::HashMap<(u32, u32, u16, u16), (u32, u32)>,
    arena: Vec<u32>,
}

impl UnpackCache {
    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.arena.clear();
    }

    pub(crate) fn bytes(&self) -> usize {
        self.index.capacity() * std::mem::size_of::<((u32, u32, u16, u16), (u32, u32))>() + self.arena.capacity() * 4
    }
}

/// Recursively unpacks shortcut `W_{u -> v}[a, b]` (with known stored cost
/// `expected_w`) into original directed edges.
/// Scans common lower neighbors in descending rank order, pre-filtering by
/// `w1 + w2` before evaluating junction turn costs and stopping immediately
/// upon finding a witness achieving `expected_w`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn unpack_shortcut(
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
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    unpack_shortcut_with_cache(tt, g, m, order, u, v, a, b, expected_w, upward, None, out)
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
    mut cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    if let Some(c) = cache.as_deref()
        && let Some(&(off, len)) = c.index.get(&(u, v, a, b))
    {
        out.extend_from_slice(&c.arena[off as usize..(off + len) as usize]);
        return Ok(());
    }
    let start_len = out.len();
    let lo = if upward { u } else { v };
    let hi = if upward { v } else { u };
    let target_thresh = f64::from(expected_w) * (1.0 + 1e-6) + 1e-6;
    let bound_w = f64::from(expected_w) * (1.0 + 1e-4) + 1e-4;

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
            best_cost = f64::from(w);
            choice = Choice::Direct(first_de);
            if best_cost <= target_thresh {
                out.push(first_de);
                if let Some(c) = cache {
                    let off = c.arena.len() as u32;
                    c.arena.push(first_de);
                    c.index.insert((u, v, a, b), (off, 1));
                }
                return Ok(());
            }
        }
    }

    // Scan common lower neighbors `z < lo` in descending rank order (high-rank
    // separator witnesses are near the top of `down.into(lo)`).
    let h = &*tt.topology;
    let down = &*tt.down;
    let d_lo = down.first[lo as usize] as usize;
    let d_hi = down.first[lo as usize + 1] as usize;
    let mut left_buf = [(0u16, 0.0f32); 16];
    let mut right_buf = [(0u16, 0.0f32); 16];
    let mut left_overflow = Vec::new();
    let mut right_overflow = Vec::new();

    'scan: for di in (d_lo..d_hi).rev() {
        let z = down.head[di];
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
        let mut nl = 0usize;
        left_overflow.clear();
        for e in tt.arc_entries(z, z_u_arc, false) {
            if e.a == a && f64::from(e.w) <= bound_w {
                if nl < 16 {
                    left_buf[nl] = (e.b, e.w);
                } else {
                    if nl == 16 {
                        left_overflow.extend_from_slice(&left_buf);
                    }
                    left_overflow.push((e.b, e.w));
                }
                nl += 1;
            }
        }
        if nl == 0 {
            continue;
        }
        let mut nr = 0usize;
        right_overflow.clear();
        for e in tt.arc_entries(z, z_v_arc, true) {
            if e.b == b && f64::from(e.w) <= bound_w {
                if nr < 16 {
                    right_buf[nr] = (e.a, e.w);
                } else {
                    if nr == 16 {
                        right_overflow.extend_from_slice(&right_buf);
                    }
                    right_overflow.push((e.a, e.w));
                }
                nr += 1;
            }
        }
        if nr == 0 {
            continue;
        }

        let left_slice = if nl <= 16 { &left_buf[..nl] } else { &left_overflow[..] };
        let right_slice = if nr <= 16 { &right_buf[..nr] } else { &right_overflow[..] };
        let node_z = order[z as usize];
        for &(p_z, w1) in left_slice {
            for &(q_z, w2) in right_slice {
                let sum_w = f64::from(w1) + f64::from(w2);
                // Turns are nonnegative, so any witness must satisfy `w1 + w2 <= expected_w`.
                if sum_w > bound_w || sum_w >= best_cost {
                    continue;
                }
                let t = closed_turn_entry(tt, g, m, z, node_z, p_z, q_z);
                if !t.is_finite() {
                    continue;
                }
                let cand = sum_w + f64::from(t);
                if cand < best_cost {
                    best_cost = cand;
                    choice = Choice::Split { z, p_z, q_z, w1, w2 };
                    if best_cost <= target_thresh {
                        break 'scan;
                    }
                }
            }
        }
    }

    match choice {
        Choice::Direct(de) => {
            out.push(de);
        }
        Choice::Split { z, p_z, q_z, w1, w2 } => {
            unpack_shortcut_with_cache(tt, g, m, order, u, z, a, p_z, w1, false, cache.as_deref_mut(), out)?;
            unpack_turn_loop_with_cache(tt, g, m, order, z, p_z, q_z, cache.as_deref_mut(), out)?;
            unpack_shortcut_with_cache(tt, g, m, order, z, v, q_z, b, w2, true, cache.as_deref_mut(), out)?;
        }
        Choice::None => return Err(()),
    }
    if let Some(c) = cache {
        let added = &out[start_len..];
        let off = c.arena.len() as u32;
        let len = added.len() as u32;
        c.arena.extend_from_slice(added);
        c.index.insert((u, v, a, b), (off, len));
    }
    Ok(())
}

/// Unpacks any lower-loop excursion(s) inside `T^*_z[p, q]` when a loop through
/// lower-ranked junctions or a self-loop stretch strictly beats the direct turn.
#[allow(clippy::too_many_arguments)]
pub(crate) fn unpack_turn_loop(tt: &TurnTable, g: &Graph, m: &Metric, order: &[u32], z: u32, p: u16, q: u16, out: &mut Vec<u32>) -> Result<(), ()> {
    unpack_turn_loop_with_cache(tt, g, m, order, z, p, q, None, out)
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
    mut cache: Option<&mut UnpackCache>,
    out: &mut Vec<u32>,
) -> Result<(), ()> {
    if !tt.has_loop(z) {
        return Ok(());
    }
    let Some(LoopEntry { w: target_w, .. }) = tt.loops_at(z).iter().copied().find(|le| le.p == p && le.q == q) else {
        return Ok(());
    };
    let node_z = order[z as usize];
    let arcs = g.out_arcs(node_z);
    let d = arcs.len();
    let raw_direct = m.turn(arcs[p as usize] ^ 1, arcs[q as usize]);
    if raw_direct.is_finite() && f64::from(raw_direct) <= f64::from(target_w) * (1.0 + 1e-6) + 1e-6 {
        return Ok(());
    }

    let mut t_raw = vec![f64::INFINITY; d * d];
    let mut turns = Vec::new();
    for (pi, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !public_weight(g, m, in_de).is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, &mut turns, |_, out_de| public_weight(g, m, out_de).is_finite());
        for (qi, &t) in turns.iter().enumerate() {
            if t.is_finite() {
                t_raw[pi * d + qi] = f64::from(t);
            }
        }
    }

    #[derive(Clone, Copy)]
    enum LoopWitness {
        None,
        SelfLoop(u32),
        Excursion { w: u32, p_w: u16, q_w: u16, w1: f32, w2: f32 },
    }
    let mut l_cost = vec![f64::INFINITY; d * d];
    let mut l_wit = vec![LoopWitness::None; d * d];

    for (qi, &de) in arcs.iter().enumerate() {
        if g.head(de) == node_z {
            let w = public_weight(g, m, de);
            if w.is_finite()
                && let Some(pi) = arcs.iter().position(|&other| other == de ^ 1)
            {
                let idx = qi * d + pi;
                if f64::from(w) < l_cost[idx] {
                    l_cost[idx] = f64::from(w);
                    l_wit[idx] = LoopWitness::SelfLoop(de);
                }
            }
        }
    }

    let down = &*tt.down;
    for (w, wz_arc) in down.into(z) {
        if tt.down_arc_len[wz_arc as usize] == 0 || tt.up_arc_len[wz_arc as usize] == 0 {
            continue;
        }
        let node_w = order[w as usize];
        let down_entries: Vec<_> = tt.arc_entries(w, wz_arc, false).collect();
        let up_entries: Vec<_> = tt.arc_entries(w, wz_arc, true).collect();
        for &e1 in &down_entries {
            for &e2 in &up_entries {
                let t = closed_turn_entry(tt, g, m, w, node_w, e1.b, e2.a);
                if !t.is_finite() {
                    continue;
                }
                let cand = f64::from(e1.w) + f64::from(t) + f64::from(e2.w);
                let idx = e1.a as usize * d + e2.b as usize;
                if cand < l_cost[idx] {
                    l_cost[idx] = cand;
                    l_wit[idx] = LoopWitness::Excursion {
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
    let mut dist = vec![(f64::INFINITY, u32::MAX); nv];
    let mut prev = vec![usize::MAX; nv];
    let mut visited = vec![false; nv];
    dist[p as usize] = (0.0, 0);
    let goal = d + q as usize;

    for _ in 0..nv {
        let mut best_u = usize::MAX;
        let mut best_d = (f64::INFINITY, u32::MAX);
        for u in 0..nv {
            if !visited[u] && (dist[u].0 < best_d.0 || (dist[u].0 == best_d.0 && dist[u].1 < best_d.1)) {
                best_d = dist[u];
                best_u = u;
            }
        }
        if best_u == usize::MAX || !best_d.0.is_finite() || best_u == goal {
            break;
        }
        visited[best_u] = true;
        if best_u < d {
            let row = &t_raw[best_u * d..(best_u + 1) * d];
            for (qi, &t) in row.iter().enumerate() {
                if !t.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + t, best_d.1 + 1);
                let dst_v = d + qi;
                if cand.0 < dist[dst_v].0 || (cand.0 == dist[dst_v].0 && cand.1 < dist[dst_v].1) {
                    dist[dst_v] = cand;
                    prev[dst_v] = best_u;
                }
            }
        } else {
            let qi = best_u - d;
            let row = &l_cost[qi * d..(qi + 1) * d];
            for (pi, &l) in row.iter().enumerate() {
                if !l.is_finite() {
                    continue;
                }
                let cand = (best_d.0 + l, best_d.1 + 1);
                if cand.0 < dist[pi].0 || (cand.0 == dist[pi].0 && cand.1 < dist[pi].1) {
                    dist[pi] = cand;
                    prev[pi] = best_u;
                }
            }
        }
    }

    if !dist[goal].0.is_finite() {
        return Err(());
    }

    let mut path = Vec::new();
    let mut cur = goal;
    while cur != p as usize {
        path.push(cur);
        cur = prev[cur];
        if cur == usize::MAX || path.len() > nv {
            return Err(());
        }
    }
    path.push(p as usize);
    path.reverse();

    for win in path.windows(2) {
        if win[0] >= d && win[1] < d {
            let qi = (win[0] - d) as u16;
            let pi = win[1] as u16;
            match l_wit[qi as usize * d + pi as usize] {
                LoopWitness::SelfLoop(de) => out.push(de),
                LoopWitness::Excursion { w, p_w, q_w, w1, w2 } => {
                    unpack_shortcut_with_cache(tt, g, m, order, z, w, qi, p_w, w1, false, cache.as_deref_mut(), out)?;
                    unpack_turn_loop_with_cache(tt, g, m, order, w, p_w, q_w, cache.as_deref_mut(), out)?;
                    unpack_shortcut_with_cache(tt, g, m, order, w, z, q_w, pi, w2, true, cache.as_deref_mut(), out)?;
                }
                LoopWitness::None => return Err(()),
            }
        }
    }
    Ok(())
}
