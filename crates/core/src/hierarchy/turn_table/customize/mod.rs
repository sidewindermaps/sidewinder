//! Parallel level-by-level customization for Turn-Table Node-Level CCH.
//!
//! 1. **Bottom-up pass** (elimination-tree leaves first):
//!    - Pulls lower triangles `x -> z -> y` and `y -> z -> x` (`z < x < y`)
//!      with `x -> z` pre-composed against `T^*_z` once per lower neighbor `z`.
//!    - Computes each junction's exact lower-loop turn closure `T^*_x` (self-
//!      loops and excursions `x -> z -> x` through lower-ranked junctions,
//!      handling turn bans, U-turn bans, and P-turns).
//!    - Locally dominance-prunes each arc direction `(x -> y)` and `(y -> x)`
//!      with `(T^*_x, T_y)` / `(T_y, T^*_x)` so only non-dominated `(a, b, w)`
//!      entries survive.
//! 2. **Optional top-down perfect customization pass** (root first):
//!    - Computes exact all-vertex shortest matrices `W_perfect` for every arc
//!      from upper triangles `x < u < v`.
//!    - Drops every basic entry `(a, b)` that is strictly beaten for every
//!      `(p, q)` pair by a path through higher junctions, keeping exact basic
//!      weights for surviving entries so every lower-triangle witness needed
//!      for unpacking remains intact.

use super::super::customize::TopologyPrep;
use super::super::{Down, Hierarchy};
use super::{Counts, Entry, LONG_ARC, LoopEntry, Profile, WIDE_PORT, pack_ports, public_weight};
use crate::cost::Metric;
use crate::graph::Graph;
use rayon::prelude::*;
use std::time::Instant;

mod bottom_up;
mod top_down;

/// Chunk size for `PagedArena` (1M entries = 8 MB per chunk, zero realloc copies).
const ARENA_CHUNK_BITS: u32 = 20;
const ARENA_CHUNK: usize = 1 << ARENA_CHUNK_BITS;
const ARENA_MASK: usize = ARENA_CHUNK - 1;

/// Safety tolerance for top-down perfect pruning so 1-ULP `f32` rounding and
/// exact ties never drop a witness required during shortcut unpacking.
const PERFECT_EPS_REL: f64 = 1e-5;

/// Chunk size per parallel batch inside an elimination-tree level so wide leaf
/// levels never materialize millions of temporary node-output buffers at once.
const LEVEL_BATCH: usize = 4096;

/// Packed span storage: bit 63 indicates the slice lives in the secondary arena
/// (`basic_arena` for `perf`, or `final_arena` for pruned `basic`).
const SPAN_ALT_ARENA: u64 = 1 << 63;

/// Append-only paged arena supporting lock-free parallel reads of committed
/// chunks across elimination-tree levels without reallocation doubling.
struct PagedArena<T: Copy> {
    chunks: Vec<Vec<T>>,
}

impl<T: Copy> PagedArena<T> {
    fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    /// Appends `slice` contiguously inside one chunk and returns its packed span
    /// `(offset << 16) | len`. Empty slices return `0`.
    fn push_slice(&mut self, slice: &[T]) -> u64 {
        let len = slice.len();
        if len == 0 {
            return 0;
        }
        assert!(len <= u16::MAX as usize, "arc entry count {len} exceeds u16::MAX");
        assert!(len <= ARENA_CHUNK, "arc entry count {len} exceeds arena chunk");
        let need_new = self.chunks.last().is_none_or(|c| c.len() + len > ARENA_CHUNK);
        if need_new {
            self.chunks.push(Vec::with_capacity(ARENA_CHUNK));
        }
        let chunk_idx = self.chunks.len() - 1;
        let chunk = &mut self.chunks[chunk_idx];
        let in_chunk = chunk.len();
        chunk.extend_from_slice(slice);
        let global_off = ((chunk_idx as u64) << ARENA_CHUNK_BITS) | (in_chunk as u64);
        (global_off << 16) | (len as u64)
    }

    #[inline(always)]
    fn get(&self, span: u64) -> &[T] {
        let len = (span & 0xFFFF) as usize;
        if len == 0 {
            return &[];
        }
        let global_off = (span >> 16) as usize;
        let chunk_idx = global_off >> ARENA_CHUNK_BITS;
        let in_chunk = global_off & ARENA_MASK;
        &self.chunks[chunk_idx][in_chunk..in_chunk + len]
    }
}

/// Bitset with 1 bit per Phase-1 `PagedArena` entry (~1.5% of arena RAM),
/// read lock-free during Phase-2 batches and updated sequentially on commit.
struct PinBits {
    chunks: Vec<Vec<u64>>,
}

impl PinBits {
    fn for_arena<T: Copy>(arena: &PagedArena<T>) -> Self {
        Self {
            chunks: arena.chunks.iter().map(|c| vec![0u64; c.len().div_ceil(64)]).collect(),
        }
    }

    #[inline(always)]
    fn is_pinned(&self, span: u64, idx: usize) -> bool {
        debug_assert_ne!(span, 0);
        debug_assert_eq!(span & SPAN_ALT_ARENA, 0);
        let global_off = (span >> 16) as usize;
        let chunk = global_off >> ARENA_CHUNK_BITS;
        let pos = (global_off & ARENA_MASK) + idx;
        (self.chunks[chunk][pos >> 6] & (1u64 << (pos & 63))) != 0
    }

    #[inline(always)]
    fn pin(&mut self, span: u64, idx: usize) {
        debug_assert_ne!(span, 0);
        debug_assert_eq!(span & SPAN_ALT_ARENA, 0);
        let global_off = (span >> 16) as usize;
        let chunk = global_off >> ARENA_CHUNK_BITS;
        let pos = (global_off & ARENA_MASK) + idx;
        self.chunks[chunk][pos >> 6] |= 1u64 << (pos & 63);
    }
}

/// Phase-2 witness match threshold: 1 ULP of `w` (always covers `f32` rounding
/// of `e.w` plus `LoopEntry.w` and stays strictly within `unpack_shortcut`'s 2-ULP target).
#[inline(always)]
fn pin_thresh(w: f32) -> f64 {
    f64::from(w) + f64::from(w.abs() * f32::EPSILON).max(1e-7)
}

#[inline(always)]
fn get_span<'a>(primary: &'a PagedArena<Entry>, alt: &'a PagedArena<Entry>, span: u64) -> &'a [Entry] {
    if span & SPAN_ALT_ARENA != 0 {
        alt.get(span & !SPAN_ALT_ARENA)
    } else {
        primary.get(span)
    }
}

/// Output of turn-table CCH customization, ready to serialize (`io::write`) or
/// wrap in memory (`TurnTable::from_customized`).
pub struct Customized {
    pub up_node_first: Vec<u32>,
    pub down_node_first: Vec<u32>,
    pub up_arc_len: Vec<u8>,
    pub down_arc_len: Vec<u8>,
    pub up_ports: Vec<u8>,
    pub up_weights: Vec<f32>,
    pub down_ports: Vec<u8>,
    pub down_weights: Vec<f32>,
    pub up_long: Vec<[u32; 2]>,
    pub down_long: Vec<[u32; 2]>,
    pub up_wide: Vec<[u32; 2]>,
    pub down_wide: Vec<[u32; 2]>,
    pub loop_bits: Vec<u32>,
    pub loop_nodes: Vec<u32>,
    pub loop_first: Vec<u32>,
    pub loop_entries: Vec<LoopEntry>,
    pub counts: Counts,
    /// Seconds: `[dir_weights, bottom_up, top_down_perfect, pack]`.
    pub seconds: [f64; 4],
}

/// Customizes `profile` on `h` with default settings (top-down perfect pruning enabled).
pub fn customize(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile) -> Customized {
    customize_with(g, h, down, profile, true, &|| false).expect("never stopped")
}

/// `customize` with cancellation check `stop` before each elimination-tree level.
pub fn customize_until(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_with(g, h, down, profile, true, stop)
}

/// Full turn-table CCH customization; `perfect_prune` enables the top-down
/// perfect customization pass that drops dominated shortcuts/entries.
pub fn customize_with(g: &Graph, h: &Hierarchy, down: &Down, profile: &Profile, perfect_prune: bool, stop: &(dyn Fn() -> bool + Sync)) -> Option<Customized> {
    customize_inner(g, h, down, profile, perfect_prune, None, stop)
}

/// `customize_with`, reusing precomputed [`TopologyPrep`] across multiple
/// profile customizations on the same hierarchy.
pub fn customize_with_prep(
    g: &Graph,
    h: &Hierarchy,
    down: &Down,
    profile: &Profile,
    perfect_prune: bool,
    prep: &TopologyPrep,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    customize_inner(g, h, down, profile, perfect_prune, Some(prep), stop)
}

/// Shared read-only graph, hierarchy, and Phase-1 arena context for per-node
/// customization and witness pinning.
#[derive(Clone, Copy)]
struct CustomizeCtx<'a, 'g> {
    g: &'g Graph,
    m: &'a Metric<'g>,
    dir_weights: &'a [f32],
    h: &'a Hierarchy,
    down: &'a Down,
    junction: &'a [u32],
    basic_up_arena: &'a PagedArena<Entry>,
    basic_down_arena: &'a PagedArena<Entry>,
    basic_up_span: &'a [u64],
    basic_down_span: &'a [u64],
    loop_arena: &'a PagedArena<LoopEntry>,
    loop_span: &'a [u64],
}

struct BottomState {
    basic_up_arena: PagedArena<Entry>,
    basic_down_arena: PagedArena<Entry>,
    basic_up_span: Vec<u64>,
    basic_down_span: Vec<u64>,
    loop_arena: PagedArena<LoopEntry>,
    loop_span: Vec<u64>,
}

struct PhaseInput<'a, 'g> {
    g: &'g Graph,
    m: &'a Metric<'g>,
    dir_weights: &'a [f32],
    h: &'a Hierarchy,
    down: &'a Down,
    prep: &'a TopologyPrep,
}

fn customize_inner(
    g: &Graph,
    h: &Hierarchy,
    down: &Down,
    profile: &Profile,
    perfect_prune: bool,
    prep: Option<&TopologyPrep>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Customized> {
    let t0 = Instant::now();
    let m = profile.metric(g);
    let dir_weights: Vec<f32> = (0..g.n_edges() as u32 * 2).into_par_iter().map(|de| public_weight(g, &m, de)).collect();
    let weights_s = t0.elapsed().as_secs_f64();

    let n = h.n_states();
    let num_arcs = h.n_arcs();
    assert_eq!(n, g.n_nodes(), "hierarchy size mismatch");

    // Phases 1 & 2 run inside this scope so any locally allocated `TopologyPrep`
    // and `dir_weights` are freed before Phase 3 packing.
    let (mut bottom, final_up_arena, final_down_arena, pruned_entries, pruned_dirs, bottom_s, perfect_s) = {
        let owned_prep;
        let prep = match prep {
            Some(p) => p,
            None => {
                owned_prep = TopologyPrep::new(h);
                &owned_prep
            }
        };
        assert_eq!(prep.junction.len(), n, "topology prep size mismatch");
        let (level_first, level_items) = prep.levels(h);
        assert_eq!(level_items.len(), n, "topology prep level items mismatch");
        assert!(
            !level_first.is_empty() && level_first[0] == 0 && *level_first.last().unwrap() as usize == n,
            "topology prep level bounds mismatch"
        );
        let input = PhaseInput {
            g,
            m: &m,
            dir_weights: &dir_weights,
            h,
            down,
            prep,
        };

        let t1 = Instant::now();
        let mut bottom = bottom_up::run_bottom_up(&input, stop)?;
        let bottom_s = t1.elapsed().as_secs_f64();

        let t2 = Instant::now();
        let top = if perfect_prune {
            top_down::run_top_down(&input, &mut bottom, stop)?
        } else {
            top_down::TopDownState::empty()
        };
        let perfect_s = t2.elapsed().as_secs_f64();
        (
            bottom,
            top.final_up_arena,
            top.final_down_arena,
            top.pruned_entries,
            top.pruned_dirs,
            bottom_s,
            perfect_s,
        )
    };

    // Free direction weights before packing final flat vectors.
    drop(dir_weights);

    // Phase 3: pack into compact flat `SWTTCH01` sections.
    let t3 = Instant::now();
    let mut counts = Counts {
        arcs: num_arcs as u64,
        pruned_dirs,
        pruned_entries,
        ..Counts::default()
    };

    let mut up_node_first = Vec::with_capacity(n + 1);
    let mut down_node_first = Vec::with_capacity(n + 1);
    let mut packed_up = PackedDirs::with_capacity(num_arcs);
    let mut packed_down = PackedDirs::with_capacity(num_arcs);

    up_node_first.push(0u32);
    down_node_first.push(0u32);

    for x in 0..n {
        let lo = h.up_first[x] as usize;
        let hi = h.up_first[x + 1] as usize;
        for a in lo..hi {
            let ue = get_span(&bottom.basic_up_arena, &final_up_arena, bottom.basic_up_span[a]);
            let de = get_span(&bottom.basic_down_arena, &final_down_arena, bottom.basic_down_span[a]);

            packed_up.push(a, ue, &mut counts);
            packed_down.push(a, de, &mut counts);
        }
        up_node_first.push(u32::try_from(packed_up.weights.len()).expect("more than 4 G upward turn-table entries"));
        down_node_first.push(u32::try_from(packed_down.weights.len()).expect("more than 4 G downward turn-table entries"));
    }
    bottom.basic_up_arena = PagedArena::new();
    bottom.basic_down_arena = PagedArena::new();
    bottom.basic_up_span = Vec::new();
    bottom.basic_down_span = Vec::new();
    drop((final_up_arena, final_down_arena));

    counts.up_entries = packed_up.weights.len() as u64;
    counts.down_entries = packed_down.weights.len() as u64;

    let mut loop_bits = vec![0u32; n.div_ceil(32)];
    let mut loop_nodes = Vec::new();
    let mut loop_first = vec![0u32];
    let mut loop_entries = Vec::new();
    for x in 0..n {
        let slice = bottom.loop_arena.get(bottom.loop_span[x]);
        if !slice.is_empty() {
            loop_bits[x >> 5] |= 1u32 << (x & 31);
            loop_nodes.push(x as u32);
            loop_entries.extend_from_slice(slice);
            loop_first.push(u32::try_from(loop_entries.len()).expect("more than 4 G loop entries"));
        }
    }
    counts.loop_nodes = loop_nodes.len() as u64;
    counts.loop_entries = loop_entries.len() as u64;
    let pack_s = t3.elapsed().as_secs_f64();

    Some(Customized {
        up_node_first,
        down_node_first,
        up_arc_len: packed_up.arc_len,
        down_arc_len: packed_down.arc_len,
        up_ports: packed_up.ports,
        up_weights: packed_up.weights,
        down_ports: packed_down.ports,
        down_weights: packed_down.weights,
        up_long: packed_up.long,
        down_long: packed_down.long,
        up_wide: packed_up.wide,
        down_wide: packed_down.wide,
        loop_bits,
        loop_nodes,
        loop_first,
        loop_entries,
        counts,
        seconds: [weights_s, bottom_s, perfect_s, pack_s],
    })
}

struct PackedDirs {
    arc_len: Vec<u8>,
    ports: Vec<u8>,
    weights: Vec<f32>,
    long: Vec<[u32; 2]>,
    wide: Vec<[u32; 2]>,
}

impl PackedDirs {
    fn with_capacity(num_arcs: usize) -> Self {
        Self {
            arc_len: Vec::with_capacity(num_arcs),
            ports: Vec::with_capacity(num_arcs),
            weights: Vec::with_capacity(num_arcs),
            long: Vec::new(),
            wide: Vec::new(),
        }
    }

    fn push(&mut self, arc_idx: usize, entries: &[Entry], counts: &mut Counts) {
        match entries.len() {
            0 => {
                counts.empty_dirs += 1;
                self.arc_len.push(0);
            }
            1 => {
                counts.single_dirs += 1;
                self.arc_len.push(1);
            }
            k if k < LONG_ARC as usize => {
                counts.multi_dirs += 1;
                self.arc_len.push(k as u8);
            }
            k => {
                counts.multi_dirs += 1;
                counts.long_arcs += 1;
                self.arc_len.push(LONG_ARC);
                self.long.push([
                    u32::try_from(arc_idx).expect("more than 4 G hierarchy arcs"),
                    u32::try_from(k).expect("more than 4 G entries on one arc"),
                ]);
            }
        }
        for &e in entries {
            let idx = self.weights.len();
            let p = pack_ports(e.a, e.b);
            if p == WIDE_PORT {
                counts.wide_ports += 1;
                self.wide.push([
                    u32::try_from(idx).expect("more than 4 G turn-table entries"),
                    (u32::from(e.a) << 16) | u32::from(e.b),
                ]);
            }
            self.ports.push(p);
            self.weights.push(e.w);
        }
    }
}

/// Fills `mat` (`d * d` in `f64`) with raw turn costs `T_v[p, q]`, masking out
/// unusable incoming or outgoing directions to `INF`.
pub(crate) fn fill_raw_turns(g: &Graph, m: &Metric, dir_weights: &[f32], v: u32, mat: &mut Vec<f64>, turns: &mut Vec<f32>) {
    let arcs = g.out_arcs(v);
    let d = arcs.len();
    mat.clear();
    mat.resize(d * d, f64::INFINITY);
    for (p, &arc_p) in arcs.iter().enumerate() {
        let in_de = arc_p ^ 1;
        if !dir_weights[in_de as usize].is_finite() {
            continue;
        }
        m.turns_from_allowed(in_de, turns, |_, out_de| dir_weights[out_de as usize].is_finite());
        let row = &mut mat[p * d..(p + 1) * d];
        for (q, &t) in turns.iter().enumerate() {
            if t.is_finite() {
                row[q] = f64::from(t);
            }
        }
    }
}

/// Same as `fill_raw_turns`, then applies stored strict lower-loop overrides `T^*_x`.
fn fill_closed_turns(g: &Graph, m: &Metric, dir_weights: &[f32], loops: &[LoopEntry], node_x: u32, mat: &mut Vec<f64>, turns: &mut Vec<f32>) {
    fill_raw_turns(g, m, dir_weights, node_x, mat, turns);
    if !loops.is_empty() {
        let d = g.out_arcs(node_x).len();
        for &le in loops {
            let idx = le.p as usize * d + le.q as usize;
            mat[idx] = mat[idx].min(f64::from(le.w));
        }
    }
}

/// Pre-composed sparse product `(outer, mid, cost)` for `W_{x -> z} (+) T^*_z`
/// or `T^*_z (+) W_{z -> x}`.
#[derive(Clone, Copy)]
struct Composed {
    outer: u16,
    mid: u16,
    w: f64,
}

fn compose_left(w_xz: &[Entry], t_z: &[f64], d_z: usize, d_x: usize, acc: &mut [f64], out: &mut Vec<Composed>) {
    for &e in w_xz {
        let row_t = &t_z[e.b as usize * d_z..(e.b as usize + 1) * d_z];
        let base = e.a as usize * d_z;
        let w1 = f64::from(e.w);
        for (q_z, &t) in row_t.iter().enumerate() {
            if t.is_finite() {
                let c = w1 + t;
                if c < acc[base + q_z] {
                    acc[base + q_z] = c;
                }
            }
        }
    }
    for a_x in 0..d_x {
        let base = a_x * d_z;
        for q_z in 0..d_z {
            let w = acc[base + q_z];
            if w.is_finite() {
                out.push(Composed {
                    outer: a_x as u16,
                    mid: q_z as u16,
                    w,
                });
            }
        }
    }
}

fn compose_right(w_zx: &[Entry], t_z: &[f64], d_z: usize, d_x: usize, acc: &mut [f64], out: &mut Vec<Composed>) {
    for &e in w_zx {
        let q_z = e.a as usize;
        let b_x = e.b as usize;
        let w2 = f64::from(e.w);
        for p_z in 0..d_z {
            let t = t_z[p_z * d_z + q_z];
            if t.is_finite() {
                let c = t + w2;
                let idx = p_z * d_x + b_x;
                if c < acc[idx] {
                    acc[idx] = c;
                }
            }
        }
    }
    for p_z in 0..d_z {
        let base = p_z * d_x;
        for b_x in 0..d_x {
            let w = acc[base + b_x];
            if w.is_finite() {
                out.push(Composed {
                    outer: b_x as u16,
                    mid: p_z as u16,
                    w,
                });
            }
        }
    }
}

/// Computes `x_to_z_out = min_{p_z} (W_{x -> z}[a_x, p_z] + T^*_z[p_z, q_z])`
/// and `z_in_to_x = min_{q_z} (T^*_z[p_z, q_z] + W_{z -> x}[q_z, b_x])`.
fn compose_with_turn(w_xz: &[Entry], w_zx: &[Entry], t_z: &[f64], d_z: usize, d_x: usize, x_to_z_out: &mut Vec<Composed>, z_in_to_x: &mut Vec<Composed>) {
    x_to_z_out.clear();
    z_in_to_x.clear();
    let len = d_x * d_z;
    if !w_xz.is_empty() {
        if len <= 256 {
            let mut acc = [f64::INFINITY; 256];
            compose_left(w_xz, t_z, d_z, d_x, &mut acc[..len], x_to_z_out);
        } else {
            let mut acc = vec![f64::INFINITY; len];
            compose_left(w_xz, t_z, d_z, d_x, &mut acc, x_to_z_out);
        }
    }
    if !w_zx.is_empty() {
        if len <= 256 {
            let mut acc = [f64::INFINITY; 256];
            compose_right(w_zx, t_z, d_z, d_x, &mut acc[..len], z_in_to_x);
        } else {
            let mut acc = vec![f64::INFINITY; len];
            compose_right(w_zx, t_z, d_z, d_x, &mut acc, z_in_to_x);
        }
    }
}

#[inline(always)]
fn relax_composed_then_entries(lhs: &[Composed], rhs: &[Entry], d_right: usize, dst: &mut [f64]) {
    for &c in lhs {
        let base = c.outer as usize * d_right;
        for &e in rhs {
            if e.a == c.mid {
                let cand = c.w + f64::from(e.w);
                let idx = base + e.b as usize;
                if cand < dst[idx] {
                    dst[idx] = cand;
                }
            }
        }
    }
}

#[inline(always)]
fn relax_entries_then_composed(lhs: &[Entry], rhs: &[Composed], d_right: usize, dst: &mut [f64]) {
    for &e in lhs {
        let base = e.a as usize * d_right;
        let w1 = f64::from(e.w);
        for &c in rhs {
            if c.mid == e.b {
                let cand = w1 + c.w;
                let idx = base + c.outer as usize;
                if cand < dst[idx] {
                    dst[idx] = cand;
                }
            }
        }
    }
}

#[derive(Default)]
struct PruneScratch {
    finite: Vec<(u16, u16, f64)>,
    finite_bi: Vec<usize>,
    active_b: Vec<u16>,
    best_cost: Vec<f64>,
    best_a: Vec<u16>,
    needed: Vec<bool>,
}

/// Dominance-prunes dense `mat` (`d_u * d_v`) with respect to `(t_u, t_v)` and
/// appends surviving `Entry`s to `out`.
///
/// When `mat` has at most 1 finite entry, `t_v` may be `None`; only `t_u`
/// reachability is checked to skip computing `T_y` for 1-entry arcs.
fn prune_local(mat: &[f64], d_u: usize, d_v: usize, t_u: &[f64], t_v: Option<&[f64]>, sc: &mut PruneScratch, out: &mut Vec<Entry>) {
    sc.finite.clear();
    for a in 0..d_u {
        let row = &mat[a * d_v..(a + 1) * d_v];
        for (b, &w) in row.iter().enumerate() {
            if w.is_finite() {
                sc.finite.push((a as u16, b as u16, w));
            }
        }
    }
    let t_v = match (sc.finite.len(), t_v) {
        (0, _) => return,
        (1, tv_opt) => {
            let (a, b, w) = sc.finite[0];
            if !(0..d_u).any(|p| t_u[p * d_u + a as usize].is_finite()) {
                return;
            }
            if let Some(tv) = tv_opt
                && !(0..d_v).any(|q| tv[b as usize * d_v + q].is_finite())
            {
                return;
            }
            out.push(Entry { a, b, w: w as f32 });
            return;
        }
        (_, Some(tv)) => tv,
        (_, None) => {
            debug_assert!(false, "t_v required when >= 2 finite entries");
            for &(a, b, w) in &sc.finite {
                if (0..d_u).any(|p| t_u[p * d_u + a as usize].is_finite()) {
                    out.push(Entry { a, b, w: w as f32 });
                }
            }
            return;
        }
    };
    // Identify active `b` columns.
    sc.active_b.clear();
    for &(_, b, _) in &sc.finite {
        if !sc.active_b.contains(&b) {
            sc.active_b.push(b);
        }
    }
    sc.active_b.sort_unstable();
    let nb = sc.active_b.len();
    sc.finite_bi.clear();
    sc.finite_bi.extend(sc.finite.iter().map(|&(_, b, _)| sc.active_b.binary_search(&b).unwrap()));

    // Step A: `best_cost[p * nb + bi] = min_a (t_u[p, a] + W[a, b])`.
    sc.best_cost.clear();
    sc.best_cost.resize(d_u * nb, f64::INFINITY);
    sc.best_a.clear();
    sc.best_a.resize(d_u * nb, u16::MAX);

    for p in 0..d_u {
        let tu_row = &t_u[p * d_u..(p + 1) * d_u];
        let bc_row = &mut sc.best_cost[p * nb..(p + 1) * nb];
        let ba_row = &mut sc.best_a[p * nb..(p + 1) * nb];
        for (&(a, _, w), &bi) in sc.finite.iter().zip(&sc.finite_bi) {
            let tu = tu_row[a as usize];
            if !tu.is_finite() {
                continue;
            }
            let c = tu + w;
            if c < bc_row[bi] {
                bc_row[bi] = c;
                ba_row[bi] = a;
            }
        }
    }

    // Step B: for each `(p, q)`, mark the winning `(a, b)` entry needed.
    sc.needed.clear();
    sc.needed.resize(d_u * d_v, false);
    for p in 0..d_u {
        let bc_row = &sc.best_cost[p * nb..(p + 1) * nb];
        let ba_row = &sc.best_a[p * nb..(p + 1) * nb];
        for q in 0..d_v {
            let mut best_tot = f64::INFINITY;
            let mut win_a = u16::MAX;
            let mut win_b = u16::MAX;
            for (bi, &b) in sc.active_b.iter().enumerate() {
                let bc = bc_row[bi];
                if !bc.is_finite() {
                    continue;
                }
                let tv = t_v[b as usize * d_v + q];
                if !tv.is_finite() {
                    continue;
                }
                let tot = bc + tv;
                if tot < best_tot {
                    best_tot = tot;
                    win_a = ba_row[bi];
                    win_b = b;
                }
            }
            if best_tot.is_finite() {
                sc.needed[win_a as usize * d_v + win_b as usize] = true;
            }
        }
    }

    for &(a, b, w) in &sc.finite {
        if sc.needed[a as usize * d_v + b as usize] {
            out.push(Entry { a, b, w: w as f32 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{Junctions, OrderParams, junction_hierarchy, junction_order};
    use super::*;
    use crate::cost::Params;
    use crate::test_support::Network;

    #[test]
    fn customize_with_prep_is_bit_identical_to_customize_with() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-900_000_000, 380_010_000],
            [-899_990_000, 380_010_000],
            [-899_980_000, 380_010_000],
        ]);
        for &(a, b) in &[(0, 1), (1, 2), (3, 4), (4, 5), (0, 3), (1, 4), (2, 5), (0, 4)] {
            net.edge(a, b);
        }
        let g = net.build();
        let j = Junctions::of(&g);
        let order = junction_order(
            &j,
            &OrderParams {
                leaf: 4,
                ..OrderParams::default()
            },
        );
        let h = junction_hierarchy(&j, &order).unwrap();
        let down = h.down();
        let prep = TopologyPrep::with_order(&h, order);
        let params = Params::builtin("safer", None).unwrap();
        let profile = Profile::of(&g, "safer", &params).unwrap();

        for perfect_prune in [false, true] {
            let a = customize_with(&g, &h, &down, &profile, perfect_prune, &|| false).unwrap();
            let b = customize_with_prep(&g, &h, &down, &profile, perfect_prune, &prep, &|| false).unwrap();
            assert_eq!(a.counts, b.counts);
            assert_eq!(a.up_node_first, b.up_node_first);
            assert_eq!(a.down_node_first, b.down_node_first);
            assert_eq!(a.up_arc_len, b.up_arc_len);
            assert_eq!(a.down_arc_len, b.down_arc_len);
            assert_eq!(a.up_ports, b.up_ports);
            assert_eq!(a.down_ports, b.down_ports);
            assert_eq!(
                a.up_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>(),
                b.up_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(
                a.down_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>(),
                b.down_weights.iter().map(|w| w.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(a.up_long, b.up_long);
            assert_eq!(a.down_long, b.down_long);
            assert_eq!(a.up_wide, b.up_wide);
            assert_eq!(a.down_wide, b.down_wide);
            assert_eq!(a.loop_bits, b.loop_bits);
            assert_eq!(a.loop_nodes, b.loop_nodes);
            assert_eq!(a.loop_first, b.loop_first);
            assert_eq!(a.loop_entries, b.loop_entries);
        }
    }

    #[test]
    fn compose_with_turn_matches_across_stack_and_heap_paths() {
        for (d_x, d_z) in [(3usize, 4usize), (17usize, 18usize)] {
            let mut t_z = vec![f64::INFINITY; d_z * d_z];
            for p in 0..d_z {
                for q in 0..d_z {
                    if (p + q) % 3 != 0 {
                        t_z[p * d_z + q] = (p + 2 * q + 1) as f64;
                    }
                }
            }
            let w_xz = vec![
                Entry { a: 0, b: 0, w: 2.0 },
                Entry { a: 0, b: 1, w: 1.5 },
                Entry {
                    a: (d_x - 1) as u16,
                    b: (d_z - 1) as u16,
                    w: 3.25,
                },
            ];
            let w_zx = vec![
                Entry { a: 1, b: 0, w: 4.0 },
                Entry {
                    a: (d_z - 1) as u16,
                    b: (d_x - 1) as u16,
                    w: 0.75,
                },
            ];
            let mut xz_out = Vec::new();
            let mut zx_in = Vec::new();
            compose_with_turn(&w_xz, &w_zx, &t_z, d_z, d_x, &mut xz_out, &mut zx_in);

            let mut ref_xz = vec![f64::INFINITY; d_x * d_z];
            for &e in &w_xz {
                for q in 0..d_z {
                    let t = t_z[e.b as usize * d_z + q];
                    if t.is_finite() {
                        let idx = e.a as usize * d_z + q;
                        ref_xz[idx] = ref_xz[idx].min(f64::from(e.w) + t);
                    }
                }
            }
            for c in &xz_out {
                assert_eq!(c.w, ref_xz[c.outer as usize * d_z + c.mid as usize]);
            }
            assert_eq!(xz_out.len(), ref_xz.iter().filter(|w| w.is_finite()).count());

            let mut ref_zx = vec![f64::INFINITY; d_z * d_x];
            for &e in &w_zx {
                for p in 0..d_z {
                    let t = t_z[p * d_z + e.a as usize];
                    if t.is_finite() {
                        let idx = p * d_x + e.b as usize;
                        ref_zx[idx] = ref_zx[idx].min(t + f64::from(e.w));
                    }
                }
            }
            for c in &zx_in {
                assert_eq!(c.w, ref_zx[c.mid as usize * d_x + c.outer as usize]);
            }
            assert_eq!(zx_in.len(), ref_zx.iter().filter(|w| w.is_finite()).count());
        }
    }
}
