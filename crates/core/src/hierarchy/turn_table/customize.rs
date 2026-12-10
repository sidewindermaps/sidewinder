//! Parallel level-by-level customization for Turn-Table Node-Level CCH (#273).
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

use super::super::customize::{HEAVY_TRIANGLES, levels};
use super::super::{Down, Hierarchy};
use super::{Counts, Entry, LONG_ARC, LoopEntry, Profile, WIDE_PORT, pack_ports, public_weight};
use crate::cost::Metric;
use crate::graph::Graph;
use rayon::prelude::*;
use std::time::Instant;

/// Chunk size for `PagedArena` (1M entries = 8 MB per chunk, zero realloc copies).
const ARENA_CHUNK_BITS: u32 = 20;
const ARENA_CHUNK: usize = 1 << ARENA_CHUNK_BITS;
const ARENA_MASK: usize = ARENA_CHUNK - 1;

/// Minimum lower/upper arcs before measuring triangle work for nested rayon.
const HEAVY_ARCS: usize = 32;

/// Safety tolerance for top-down perfect pruning so 1-ULP `f32` rounding and
/// exact ties never drop a witness required during shortcut unpacking.
const PERFECT_EPS_REL: f64 = 1e-5;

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

/// Chunk size per parallel batch inside an elimination-tree level so wide leaf
/// levels never materialize millions of temporary `NodeOut` buffers at once.
const LEVEL_BATCH: usize = 4096;

/// Packed span storage: bit 63 indicates the slice lives in the secondary arena
/// (`basic_arena` for `perf`, or `final_arena` for pruned `basic`).
const SPAN_ALT_ARENA: u64 = 1 << 63;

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
    let t0 = Instant::now();
    let m = profile.metric(g);
    let dir_weights: Vec<f32> = (0..g.n_edges() as u32 * 2).into_par_iter().map(|de| public_weight(g, &m, de)).collect();
    let weights_s = t0.elapsed().as_secs_f64();

    let n = h.n_states();
    let num_arcs = h.n_arcs();
    assert_eq!(n, g.n_nodes(), "hierarchy size mismatch");

    let mut junction = vec![0u32; n];
    for (v, &r) in h.rank.iter().enumerate() {
        junction[r as usize] = v as u32;
    }
    let (first, items) = levels(h);

    // Phase 1: bottom-up customization + local dominance pruning + T^* closure.
    let t1 = Instant::now();
    let mut basic_up_arena = PagedArena::<Entry>::new();
    let mut basic_down_arena = PagedArena::<Entry>::new();
    let mut basic_up_span = vec![0u64; num_arcs];
    let mut basic_down_span = vec![0u64; num_arcs];

    let mut loop_arena = PagedArena::<LoopEntry>::new();
    let mut loop_span = vec![0u64; n];

    for l in 0..first.len() - 1 {
        if stop() {
            return None;
        }
        let level = &items[first[l] as usize..first[l + 1] as usize];
        for batch in level.chunks(LEVEL_BATCH) {
            let level_out: Vec<NodeBottomOut> = batch
                .par_iter()
                .map_init(BottomScratch::default, |sc, &x| {
                    customize_node_bottom_up(
                        g,
                        &m,
                        &dir_weights,
                        h,
                        down,
                        &junction,
                        &basic_up_arena,
                        &basic_down_arena,
                        &basic_up_span,
                        &basic_down_span,
                        &loop_arena,
                        &loop_span,
                        x,
                        sc,
                    )
                })
                .collect();

            for out in level_out {
                let x = out.x;
                if !out.loops.is_empty() {
                    loop_span[x as usize] = loop_arena.push_slice(&out.loops);
                }
                let lo = h.up_first[x as usize] as usize;
                let du = h.up_first[x as usize + 1] as usize - lo;
                for i in 0..du {
                    let u_lo = out.up_off[i] as usize;
                    let u_hi = out.up_off[i + 1] as usize;
                    basic_up_span[lo + i] = basic_up_arena.push_slice(&out.up_entries[u_lo..u_hi]);
                    let d_lo = out.down_off[i] as usize;
                    let d_hi = out.down_off[i + 1] as usize;
                    basic_down_span[lo + i] = basic_down_arena.push_slice(&out.down_entries[d_lo..d_hi]);
                }
            }
        }
    }
    let bottom_s = t1.elapsed().as_secs_f64();

    // Phase 2: optional top-down perfect customization & dominated-entry pruning.
    // Overwrites `basic_up_span` / `basic_down_span` in place (marking partially
    // pruned arcs with `SPAN_ALT_ARENA` into `final_*_arena`), then drops `perf`
    // arenas before Phase 3 packing to keep peak RAM low.
    let t2 = Instant::now();
    let mut pruned_entries = 0u64;
    let mut pruned_dirs = 0u64;
    let mut final_up_arena = PagedArena::<Entry>::new();
    let mut final_down_arena = PagedArena::<Entry>::new();

    if perfect_prune {
        let mut perf_up_arena = PagedArena::<Entry>::new();
        let mut perf_down_arena = PagedArena::<Entry>::new();
        let mut perf_up_span = vec![0u64; num_arcs];
        let mut perf_down_span = vec![0u64; num_arcs];

        for l in (0..first.len() - 1).rev() {
            if stop() {
                return None;
            }
            let level = &items[first[l] as usize..first[l + 1] as usize];
            for batch in level.chunks(LEVEL_BATCH) {
                let level_out: Vec<NodeTopOut> = batch
                    .par_iter()
                    .map_init(TopScratch::default, |sc, &x| {
                        customize_node_top_down(
                            g,
                            &m,
                            &dir_weights,
                            h,
                            &junction,
                            &basic_up_arena,
                            &basic_down_arena,
                            &basic_up_span,
                            &basic_down_span,
                            &perf_up_arena,
                            &perf_down_arena,
                            &perf_up_span,
                            &perf_down_span,
                            &loop_arena,
                            &loop_span,
                            x,
                            sc,
                        )
                    })
                    .collect();

                for out in level_out {
                    let x = out.x;
                    let lo = h.up_first[x as usize] as usize;
                    let du = h.up_first[x as usize + 1] as usize - lo;
                    pruned_entries += out.pruned_entries;
                    pruned_dirs += out.pruned_dirs;
                    if out.unchanged {
                        for i in 0..du {
                            perf_up_span[lo + i] = basic_up_span[lo + i] | SPAN_ALT_ARENA;
                            perf_down_span[lo + i] = basic_down_span[lo + i] | SPAN_ALT_ARENA;
                        }
                    } else {
                        for i in 0..du {
                            let pu_lo = out.perf_up_off[i] as usize;
                            let pu_hi = out.perf_up_off[i + 1] as usize;
                            perf_up_span[lo + i] = perf_up_arena.push_slice(&out.perf_up_entries[pu_lo..pu_hi]);
                            let pd_lo = out.perf_down_off[i] as usize;
                            let pd_hi = out.perf_down_off[i + 1] as usize;
                            perf_down_span[lo + i] = perf_down_arena.push_slice(&out.perf_down_entries[pd_lo..pd_hi]);

                            let ku_lo = out.kept_up_off[i] as usize;
                            let ku_hi = out.kept_up_off[i + 1] as usize;
                            let ku = &out.kept_up_entries[ku_lo..ku_hi];
                            let orig_u_len = (basic_up_span[lo + i] & 0xFFFF) as usize;
                            if ku.is_empty() {
                                basic_up_span[lo + i] = 0;
                            } else if ku.len() < orig_u_len {
                                basic_up_span[lo + i] = final_up_arena.push_slice(ku) | SPAN_ALT_ARENA;
                            }

                            let kd_lo = out.kept_down_off[i] as usize;
                            let kd_hi = out.kept_down_off[i + 1] as usize;
                            let kd = &out.kept_down_entries[kd_lo..kd_hi];
                            let orig_d_len = (basic_down_span[lo + i] & 0xFFFF) as usize;
                            if kd.is_empty() {
                                basic_down_span[lo + i] = 0;
                            } else if kd.len() < orig_d_len {
                                basic_down_span[lo + i] = final_down_arena.push_slice(kd) | SPAN_ALT_ARENA;
                            }
                        }
                    }
                }
            }
        }
    }
    let perfect_s = t2.elapsed().as_secs_f64();

    // Free customization temporaries before packing final flat vectors.
    drop(dir_weights);
    drop(junction);
    drop((first, items));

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
    let mut up_arc_len = Vec::with_capacity(num_arcs);
    let mut down_arc_len = Vec::with_capacity(num_arcs);
    let mut up_ports = Vec::with_capacity(num_arcs);
    let mut up_weights = Vec::with_capacity(num_arcs);
    let mut down_ports = Vec::with_capacity(num_arcs);
    let mut down_weights = Vec::with_capacity(num_arcs);
    let mut up_long = Vec::new();
    let mut down_long = Vec::new();
    let mut up_wide = Vec::new();
    let mut down_wide = Vec::new();

    up_node_first.push(0u32);
    down_node_first.push(0u32);

    for x in 0..n {
        let lo = h.up_first[x] as usize;
        let hi = h.up_first[x + 1] as usize;
        for a in lo..hi {
            let ue = get_span(&basic_up_arena, &final_up_arena, basic_up_span[a]);
            let de = get_span(&basic_down_arena, &final_down_arena, basic_down_span[a]);

            pack_dir(a, ue, &mut up_arc_len, &mut up_ports, &mut up_weights, &mut up_long, &mut up_wide, &mut counts);
            pack_dir(
                a,
                de,
                &mut down_arc_len,
                &mut down_ports,
                &mut down_weights,
                &mut down_long,
                &mut down_wide,
                &mut counts,
            );
        }
        up_node_first.push(u32::try_from(up_weights.len()).expect("more than 4 G upward turn-table entries"));
        down_node_first.push(u32::try_from(down_weights.len()).expect("more than 4 G downward turn-table entries"));
    }
    drop((
        basic_up_arena,
        basic_down_arena,
        final_up_arena,
        final_down_arena,
        basic_up_span,
        basic_down_span,
    ));
    counts.up_entries = up_weights.len() as u64;
    counts.down_entries = down_weights.len() as u64;

    let mut loop_bits = vec![0u32; n.div_ceil(32)];
    let mut loop_nodes = Vec::new();
    let mut loop_first = vec![0u32];
    let mut loop_entries = Vec::new();
    for x in 0..n {
        let slice = loop_arena.get(loop_span[x]);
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
        up_arc_len,
        down_arc_len,
        up_ports,
        up_weights,
        down_ports,
        down_weights,
        up_long,
        down_long,
        up_wide,
        down_wide,
        loop_bits,
        loop_nodes,
        loop_first,
        loop_entries,
        counts,
        seconds: [weights_s, bottom_s, perfect_s, pack_s],
    })
}

#[allow(clippy::too_many_arguments)]
fn pack_dir(
    arc_idx: usize,
    entries: &[Entry],
    arc_len: &mut Vec<u8>,
    ports: &mut Vec<u8>,
    weights: &mut Vec<f32>,
    long: &mut Vec<[u32; 2]>,
    wide: &mut Vec<[u32; 2]>,
    counts: &mut Counts,
) {
    match entries.len() {
        0 => {
            counts.empty_dirs += 1;
            arc_len.push(0);
        }
        1 => {
            counts.single_dirs += 1;
            arc_len.push(1);
        }
        k if k < LONG_ARC as usize => {
            counts.multi_dirs += 1;
            arc_len.push(k as u8);
        }
        k => {
            counts.multi_dirs += 1;
            counts.long_arcs += 1;
            arc_len.push(LONG_ARC);
            long.push([arc_idx as u32, k as u32]);
        }
    }
    for &e in entries {
        let idx = weights.len();
        let p = pack_ports(e.a, e.b);
        if p == WIDE_PORT {
            counts.wide_ports += 1;
            wide.push([idx as u32, (u32::from(e.a) << 16) | u32::from(e.b)]);
        }
        ports.push(p);
        weights.push(e.w);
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

/// Pre-composed sparse product `(A, Q, cost)` for `W_{x -> z} (+) T^*_z` (or `T^*_z (+) W_{z -> x}`).
#[derive(Clone, Copy)]
struct Composed {
    outer: u16,
    mid: u16,
    w: f64,
}

#[derive(Default)]
struct BottomScratch {
    turns: Vec<f32>,
    t_x_raw: Vec<f64>,
    t_x_star: Vec<f64>,
    t_z: Vec<f64>,
    t_y: Vec<f64>,
    loop_ex: Vec<f64>,
    step_mat: Vec<f64>,
    arc_off: Vec<usize>,
    own_up: Vec<f64>,
    own_down: Vec<f64>,
    x_to_z_out: Vec<Composed>,
    z_in_to_x: Vec<Composed>,
    prune_sc: PruneScratch,
}

#[derive(Default)]
struct PruneScratch {
    finite: Vec<(u16, u16, f64)>,
    active_b: Vec<u16>,
    best_cost: Vec<f64>,
    best_a: Vec<u16>,
    needed: Vec<bool>,
}

struct NodeBottomOut {
    x: u32,
    loops: Vec<LoopEntry>,
    up_off: Vec<u32>,
    up_entries: Vec<Entry>,
    down_off: Vec<u32>,
    down_entries: Vec<Entry>,
}

/// Computes `X_to_Z_out` = `min_{p_z} (W_{x -> z}[a_x, p_z] + T^*_z[p_z, q_z])`
/// and `Z_in_to_X` = `min_{q_z} (T^*_z[p_z, q_z] + W_{z -> x}[q_z, b_x])`.
fn compose_with_turn(w_xz: &[Entry], w_zx: &[Entry], t_z: &[f64], d_z: usize, d_x: usize, x_to_z_out: &mut Vec<Composed>, z_in_to_x: &mut Vec<Composed>) {
    x_to_z_out.clear();
    z_in_to_x.clear();
    if !w_xz.is_empty() {
        // Group by (a_x, q_z) via small dense accumulator when d_x * d_z is small.
        if d_x * d_z <= 256 {
            let mut acc = [f64::INFINITY; 256];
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
                        x_to_z_out.push(Composed {
                            outer: a_x as u16,
                            mid: q_z as u16,
                            w,
                        });
                    }
                }
            }
        } else {
            let mut acc = vec![f64::INFINITY; d_x * d_z];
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
                        x_to_z_out.push(Composed {
                            outer: a_x as u16,
                            mid: q_z as u16,
                            w,
                        });
                    }
                }
            }
        }
    }
    if !w_zx.is_empty() {
        if d_z * d_x <= 256 {
            let mut acc = [f64::INFINITY; 256];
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
                        z_in_to_x.push(Composed {
                            outer: b_x as u16,
                            mid: p_z as u16,
                            w,
                        });
                    }
                }
            }
        } else {
            let mut acc = vec![f64::INFINITY; d_z * d_x];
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
                        z_in_to_x.push(Composed {
                            outer: b_x as u16,
                            mid: p_z as u16,
                            w,
                        });
                    }
                }
            }
        }
    }
}

/// Pulls all lower triangles through one lower neighbor `z` of `x` (arc `zx`),
/// and updates `loop_ex` for the excursion `x -> z -> x`.
#[allow(clippy::too_many_arguments)]
fn pull_lower_neighbor(
    g: &Graph,
    m: &Metric,
    dir_weights: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    basic_up_arena: &PagedArena<Entry>,
    basic_down_arena: &PagedArena<Entry>,
    basic_up_span: &[u64],
    basic_down_span: &[u64],
    loop_arena: &PagedArena<LoopEntry>,
    loop_span: &[u64],
    up: &[u32],
    d_x: usize,
    arc_off: &[usize],
    z: u32,
    zx: u32,
    own_up: &mut [f64],
    own_down: &mut [f64],
    loop_ex: &mut [f64],
    t_z: &mut Vec<f64>,
    turns: &mut Vec<f32>,
    x_to_z_out: &mut Vec<Composed>,
    z_in_to_x: &mut Vec<Composed>,
) {
    let w_xz = basic_down_arena.get(basic_down_span[zx as usize]);
    let w_zx = basic_up_arena.get(basic_up_span[zx as usize]);
    if w_xz.is_empty() && w_zx.is_empty() {
        return;
    }
    let v_z = junction[z as usize];
    let d_z = g.out_arcs(v_z).len();
    fill_closed_turns(g, m, dir_weights, loop_arena.get(loop_span[z as usize]), v_z, t_z, turns);
    compose_with_turn(w_xz, w_zx, t_z, d_z, d_x, x_to_z_out, z_in_to_x);

    // Lower excursion `x -> z -> x`: `(q', q_z) in x_to_z_out` + `(q_z, p') in w_zx`.
    if !x_to_z_out.is_empty() && !w_zx.is_empty() {
        for &c in x_to_z_out.iter() {
            let base = c.outer as usize * d_x;
            for &e in w_zx {
                if e.a == c.mid {
                    let cand = c.w + f64::from(e.w);
                    let idx = base + e.b as usize;
                    if cand < loop_ex[idx] {
                        loop_ex[idx] = cand;
                    }
                }
            }
        }
    }

    if x_to_z_out.is_empty() && z_in_to_x.is_empty() {
        return;
    }
    let end = h.up_first[z as usize + 1] as usize;
    let mut k = 0usize;
    for zy in zx as usize + 1..end {
        let y = h.up_head[zy];
        k += up[k..].partition_point(|&t| t < y);
        if k >= up.len() || up[k] != y {
            continue;
        }
        let d_y = g.out_arcs(junction[y as usize]).len();
        let off = arc_off[k];
        if !x_to_z_out.is_empty() {
            let w_zy = basic_up_arena.get(basic_up_span[zy]);
            if !w_zy.is_empty() {
                let dst = &mut own_up[off..off + d_x * d_y];
                for &c in x_to_z_out.iter() {
                    let base = c.outer as usize * d_y;
                    for &e in w_zy {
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
        }
        if !z_in_to_x.is_empty() {
            let w_yz = basic_down_arena.get(basic_down_span[zy]);
            if !w_yz.is_empty() {
                let dst = &mut own_down[off..off + d_y * d_x];
                for &e in w_yz {
                    let base = e.a as usize * d_x;
                    let w1 = f64::from(e.w);
                    for &c in z_in_to_x.iter() {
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
        }
    }
}

/// Computes `T^*_x` from raw `T_x` and lower excursions `loop_ex`, returning
/// only strict overrides `(closed as f32) < (raw as f32)`.
fn close_turn_table(t_raw: &[f64], loop_ex: &[f64], d: usize, t_star: &mut Vec<f64>, step_mat: &mut Vec<f64>) -> Vec<LoopEntry> {
    t_star.clear();
    t_star.extend_from_slice(t_raw);
    if !loop_ex.iter().any(|w| w.is_finite()) {
        return Vec::new();
    }
    // `e[p, p']` = min cost from arriving `p` to arriving `p'` via >= 0 excursions.
    step_mat.clear();
    step_mat.resize(d * d, f64::INFINITY);
    for p in 0..d {
        step_mat[p * d + p] = 0.0;
        for q in 0..d {
            let t = t_raw[p * d + q];
            if !t.is_finite() {
                continue;
            }
            let l_row = &loop_ex[q * d..(q + 1) * d];
            for (p2, &l) in l_row.iter().enumerate() {
                if l.is_finite() {
                    let c = t + l;
                    let idx = p * d + p2;
                    if c < step_mat[idx] {
                        step_mat[idx] = c;
                    }
                }
            }
        }
    }
    for k in 0..d {
        for i in 0..d {
            let e_ik = step_mat[i * d + k];
            if !e_ik.is_finite() {
                continue;
            }
            for j in 0..d {
                let c = e_ik + step_mat[k * d + j];
                if c < step_mat[i * d + j] {
                    step_mat[i * d + j] = c;
                }
            }
        }
    }
    let mut overrides = Vec::new();
    for p in 0..d {
        for q in 0..d {
            let mut best = t_raw[p * d + q];
            for p2 in 0..d {
                let e = step_mat[p * d + p2];
                let t = t_raw[p2 * d + q];
                if e.is_finite() && t.is_finite() {
                    let c = e + t;
                    if c < best {
                        best = c;
                    }
                }
            }
            t_star[p * d + q] = best;
            let raw = t_raw[p * d + q];
            if best.is_finite() && (!raw.is_finite() || (best as f32) < (raw as f32)) {
                overrides.push(LoopEntry {
                    p: p as u16,
                    q: q as u16,
                    w: best as f32,
                });
            }
        }
    }
    overrides
}

/// Dominance-prunes dense `mat` (`d_u * d_v`) with respect to `(t_u, t_v)` and
/// appends surviving `Entry`s to `out`.
///
/// When `mat` has at most 1 finite entry, `t_v` may be empty (`&[]`); only `t_u`
/// reachability is checked to skip computing `T_y` for 1-entry arcs.
#[allow(clippy::too_many_arguments)]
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
    if sc.finite.is_empty() {
        return;
    }
    if sc.finite.len() == 1 {
        let (a, b, w) = sc.finite[0];
        let reachable_u = (0..d_u).any(|p| t_u[p * d_u + a as usize].is_finite());
        if !reachable_u {
            return;
        }
        if let Some(tv) = t_v {
            let reachable_v = (0..d_v).any(|q| tv[b as usize * d_v + q].is_finite());
            if !reachable_v {
                return;
            }
        }
        out.push(Entry { a, b, w: w as f32 });
        return;
    }
    let t_v = t_v.expect("t_v required when >= 2 finite entries");
    // Identify active `b` columns.
    sc.active_b.clear();
    for &(_, b, _) in &sc.finite {
        if !sc.active_b.contains(&b) {
            sc.active_b.push(b);
        }
    }
    sc.active_b.sort_unstable();
    let nb = sc.active_b.len();

    // Step A: `best_cost[p * nb + bi] = min_a (t_u[p, a] + W[a, b])`.
    sc.best_cost.clear();
    sc.best_cost.resize(d_u * nb, f64::INFINITY);
    sc.best_a.clear();
    sc.best_a.resize(d_u * nb, u16::MAX);

    for p in 0..d_u {
        let tu_row = &t_u[p * d_u..(p + 1) * d_u];
        let bc_row = &mut sc.best_cost[p * nb..(p + 1) * nb];
        let ba_row = &mut sc.best_a[p * nb..(p + 1) * nb];
        for &(a, b, w) in &sc.finite {
            let tu = tu_row[a as usize];
            if !tu.is_finite() {
                continue;
            }
            let bi = sc.active_b.iter().position(|&x| x == b).unwrap();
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

#[allow(clippy::too_many_arguments)]
fn customize_node_bottom_up(
    g: &Graph,
    m: &Metric,
    dir_weights: &[f32],
    h: &Hierarchy,
    down: &Down,
    junction: &[u32],
    basic_up_arena: &PagedArena<Entry>,
    basic_down_arena: &PagedArena<Entry>,
    basic_up_span: &[u64],
    basic_down_span: &[u64],
    loop_arena: &PagedArena<LoopEntry>,
    loop_span: &[u64],
    x: u32,
    sc: &mut BottomScratch,
) -> NodeBottomOut {
    let v_x = junction[x as usize];
    let arcs_x = g.out_arcs(v_x);
    let d_x = arcs_x.len();
    let up = h.up(x);
    let du = up.len();

    sc.arc_off.clear();
    sc.arc_off.reserve(du + 1);
    let mut total_cells = 0usize;
    for &y in up {
        sc.arc_off.push(total_cells);
        total_cells += d_x * g.out_arcs(junction[y as usize]).len();
    }
    sc.arc_off.push(total_cells);

    sc.own_up.clear();
    sc.own_up.resize(total_cells, f64::INFINITY);
    sc.own_down.clear();
    sc.own_down.resize(total_cells, f64::INFINITY);
    sc.loop_ex.clear();
    sc.loop_ex.resize(d_x * d_x, f64::INFINITY);

    // Seed original stretches from `v_x` (to higher junctions or self-loops).
    for (a, &de) in arcs_x.iter().enumerate() {
        let head_v = g.head(de);
        if head_v == v_x {
            let w = dir_weights[de as usize];
            if w.is_finite() {
                // Self-loop stretch `de` leaves on port `a` and arrives on port `p` where `arcs_x[p] == de ^ 1`.
                if let Some(p) = arcs_x.iter().position(|&other| other == de ^ 1) {
                    let idx = a * d_x + p;
                    sc.loop_ex[idx] = sc.loop_ex[idx].min(f64::from(w));
                }
            }
            continue;
        }
        let r = h.rank[head_v as usize];
        if r > x {
            let i = up.binary_search(&r).expect("stretch missing from hierarchy");
            let arcs_y = g.out_arcs(head_v);
            let d_y = arcs_y.len();
            let b = arcs_y.iter().position(|&other| other == de ^ 1).expect("reverse arc missing");
            let off = sc.arc_off[i];
            let wf = dir_weights[de as usize];
            if wf.is_finite() {
                let idx = off + a * d_y + b;
                sc.own_up[idx] = sc.own_up[idx].min(f64::from(wf));
            }
            let wb = dir_weights[(de ^ 1) as usize];
            if wb.is_finite() {
                let idx = off + b * d_x + a;
                sc.own_down[idx] = sc.own_down[idx].min(f64::from(wb));
            }
        }
    }

    // Pull lower triangles `x -> z -> y`, `y -> z -> x`, and excursions `x -> z -> x`.
    let (dl, dh) = (down.first[x as usize] as usize, down.first[x as usize + 1] as usize);
    let work: usize = if dh - dl < HEAVY_ARCS {
        0
    } else {
        (dl..dh)
            .map(|i| h.up_first[down.head[i] as usize + 1] as usize - down.arc[i] as usize - 1)
            .sum()
    };

    if dh > dl && work >= HEAVY_TRIANGLES {
        let arc_off = &sc.arc_off;
        let (p_up, p_down, p_loop) = (dl..dh)
            .into_par_iter()
            .with_min_len(16)
            .fold(
                || {
                    (
                        vec![f64::INFINITY; total_cells],
                        vec![f64::INFINITY; total_cells],
                        vec![f64::INFINITY; d_x * d_x],
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )
                },
                |(mut o_up, mut o_down, mut l_ex, mut t_z, mut turns, mut xz_out, mut zx_in), i| {
                    pull_lower_neighbor(
                        g,
                        m,
                        dir_weights,
                        h,
                        junction,
                        basic_up_arena,
                        basic_down_arena,
                        basic_up_span,
                        basic_down_span,
                        loop_arena,
                        loop_span,
                        up,
                        d_x,
                        arc_off,
                        down.head[i],
                        down.arc[i],
                        &mut o_up,
                        &mut o_down,
                        &mut l_ex,
                        &mut t_z,
                        &mut turns,
                        &mut xz_out,
                        &mut zx_in,
                    );
                    (o_up, o_down, l_ex, t_z, turns, xz_out, zx_in)
                },
            )
            .map(|(u, d, l, _, _, _, _)| (u, d, l))
            .reduce(
                || {
                    (
                        vec![f64::INFINITY; total_cells],
                        vec![f64::INFINITY; total_cells],
                        vec![f64::INFINITY; d_x * d_x],
                    )
                },
                |(mut au, mut ad, mut al), (bu, bd, bl)| {
                    for (a, b) in au.iter_mut().zip(&bu) {
                        *a = a.min(*b);
                    }
                    for (a, b) in ad.iter_mut().zip(&bd) {
                        *a = a.min(*b);
                    }
                    for (a, b) in al.iter_mut().zip(&bl) {
                        *a = a.min(*b);
                    }
                    (au, ad, al)
                },
            );
        for (a, b) in sc.own_up.iter_mut().zip(&p_up) {
            *a = a.min(*b);
        }
        for (a, b) in sc.own_down.iter_mut().zip(&p_down) {
            *a = a.min(*b);
        }
        for (a, b) in sc.loop_ex.iter_mut().zip(&p_loop) {
            *a = a.min(*b);
        }
    } else {
        for i in dl..dh {
            pull_lower_neighbor(
                g,
                m,
                dir_weights,
                h,
                junction,
                basic_up_arena,
                basic_down_arena,
                basic_up_span,
                basic_down_span,
                loop_arena,
                loop_span,
                up,
                d_x,
                &sc.arc_off,
                down.head[i],
                down.arc[i],
                &mut sc.own_up,
                &mut sc.own_down,
                &mut sc.loop_ex,
                &mut sc.t_z,
                &mut sc.turns,
                &mut sc.x_to_z_out,
                &mut sc.z_in_to_x,
            );
        }
    }

    // Compute raw `T_x` and close it with `loop_ex` into `T^*_x`.
    fill_raw_turns(g, m, dir_weights, v_x, &mut sc.t_x_raw, &mut sc.turns);
    let loops = close_turn_table(&sc.t_x_raw, &sc.loop_ex, d_x, &mut sc.t_x_star, &mut sc.step_mat);

    // Locally dominance-prune each arc direction.
    let mut up_off = Vec::with_capacity(du + 1);
    let mut down_off = Vec::with_capacity(du + 1);
    let mut up_entries = Vec::with_capacity(du * 2);
    let mut down_entries = Vec::with_capacity(du * 2);
    up_off.push(0u32);
    down_off.push(0u32);

    for (i, &y) in up.iter().enumerate() {
        let v_y = junction[y as usize];
        let d_y = g.out_arcs(v_y).len();
        let off = sc.arc_off[i];
        let up_mat = &sc.own_up[off..off + d_x * d_y];
        let down_mat = &sc.own_down[off..off + d_y * d_x];

        let up_fin = up_mat.iter().filter(|w| w.is_finite()).count();
        let down_fin = down_mat.iter().filter(|w| w.is_finite()).count();
        let need_ty = up_fin >= 2 || down_fin >= 1;
        if need_ty {
            fill_raw_turns(g, m, dir_weights, v_y, &mut sc.t_y, &mut sc.turns);
        }
        let ty_opt = need_ty.then_some(sc.t_y.as_slice());

        if up_fin > 0 {
            prune_local(up_mat, d_x, d_y, &sc.t_x_star, ty_opt, &mut sc.prune_sc, &mut up_entries);
        }
        if down_fin > 0 {
            prune_local(down_mat, d_y, d_x, sc.t_y.as_slice(), Some(&sc.t_x_star), &mut sc.prune_sc, &mut down_entries);
        }
        up_off.push(up_entries.len() as u32);
        down_off.push(down_entries.len() as u32);
    }

    NodeBottomOut {
        x,
        loops,
        up_off,
        up_entries,
        down_off,
        down_entries,
    }
}

#[derive(Default)]
struct TopScratch {
    turns: Vec<f32>,
    t_x: Vec<f64>,
    tmp_t: Vec<f64>,
    tmp_xu: Vec<Composed>,
    tmp_ux: Vec<Composed>,
    t_ups_off: Vec<usize>,
    t_ups: Vec<f64>,
    x_to_u_off: Vec<usize>,
    x_to_u_out: Vec<Composed>,
    u_in_to_x_off: Vec<usize>,
    u_in_to_x: Vec<Composed>,
    arc_off: Vec<usize>,
    perf_up: Vec<f64>,
    perf_down: Vec<f64>,
    a_pb: Vec<f64>,
    m_perf: Vec<f64>,
    prune_sc: PruneScratch,
}

struct NodeTopOut {
    x: u32,
    unchanged: bool,
    pruned_entries: u64,
    pruned_dirs: u64,
    perf_up_off: Vec<u32>,
    perf_up_entries: Vec<Entry>,
    perf_down_off: Vec<u32>,
    perf_down_entries: Vec<Entry>,
    kept_up_off: Vec<u32>,
    kept_up_entries: Vec<Entry>,
    kept_down_off: Vec<u32>,
    kept_down_entries: Vec<Entry>,
}

/// Filters `basic` entries against exact `perf_mat` under `(t_u, t_v)` with
/// strict tolerance `PERFECT_EPS_REL`, keeping every basic entry within
/// `M_perf[p, q] + eps` for at least one `(p, q)` so no unpacking witness is
/// ever dropped.
#[allow(clippy::too_many_arguments)]
fn filter_basic_against_perfect(
    basic: &[Entry],
    perf_mat: &[f64],
    d_u: usize,
    d_v: usize,
    t_u: &[f64],
    t_v: &[f64],
    a_pb: &mut Vec<f64>,
    m_perf: &mut Vec<f64>,
    out: &mut Vec<Entry>,
) -> (u64, u64) {
    if basic.is_empty() {
        return (0, 0);
    }
    // Compute `M_perf[p, q] = min_{a, b} (t_u[p, a] + perf_mat[a, b] + t_v[b, q])`.
    m_perf.clear();
    m_perf.resize(d_u * d_v, f64::INFINITY);
    // Factor via `A[p, b] = min_a (t_u[p, a] + perf_mat[a, b])`.
    a_pb.clear();
    a_pb.resize(d_u * d_v, f64::INFINITY);
    for a in 0..d_u {
        let p_row = &perf_mat[a * d_v..(a + 1) * d_v];
        for (b, &w) in p_row.iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            for p in 0..d_u {
                let tu = t_u[p * d_u + a];
                if tu.is_finite() {
                    let c = tu + w;
                    let idx = p * d_v + b;
                    if c < a_pb[idx] {
                        a_pb[idx] = c;
                    }
                }
            }
        }
    }
    for p in 0..d_u {
        let a_row = &a_pb[p * d_v..(p + 1) * d_v];
        let mp_row = &mut m_perf[p * d_v..(p + 1) * d_v];
        for (b, &apb) in a_row.iter().enumerate() {
            if !apb.is_finite() {
                continue;
            }
            let tv_row = &t_v[b * d_v..(b + 1) * d_v];
            for (q, &tv) in tv_row.iter().enumerate() {
                if tv.is_finite() {
                    let c = apb + tv;
                    if c < mp_row[q] {
                        mp_row[q] = c;
                    }
                }
            }
        }
    }

    let before = out.len();
    for &e in basic {
        let a = e.a as usize;
        let b = e.b as usize;
        let w = f64::from(e.w);
        let tv_row = &t_v[b * d_v..(b + 1) * d_v];
        let mut keep = false;
        'outer: for p in 0..d_u {
            let tu = t_u[p * d_u + a];
            if !tu.is_finite() {
                continue;
            }
            let base = tu + w;
            let mp_row = &m_perf[p * d_v..(p + 1) * d_v];
            for (q, &tv) in tv_row.iter().enumerate() {
                if !tv.is_finite() {
                    continue;
                }
                let mp = mp_row[q];
                let eps = PERFECT_EPS_REL * mp.max(1.0);
                if base + tv <= mp + eps {
                    keep = true;
                    break 'outer;
                }
            }
        }
        if keep {
            out.push(e);
        }
    }
    let kept = out.len() - before;
    let dropped_entries = (basic.len() - kept) as u64;
    let dropped_dir = u64::from(kept == 0);
    (dropped_entries, dropped_dir)
}

#[allow(clippy::too_many_arguments)]
fn pull_upper_pair(
    h: &Hierarchy,
    junction: &[u32],
    g: &Graph,
    basic_up_arena: &PagedArena<Entry>,
    basic_down_arena: &PagedArena<Entry>,
    perf_up_arena: &PagedArena<Entry>,
    perf_down_arena: &PagedArena<Entry>,
    perf_up_span: &[u64],
    perf_down_span: &[u64],
    up: &[u32],
    d_x: usize,
    arc_off: &[usize],
    x_to_u_off: &[usize],
    x_to_u_out: &[Composed],
    u_in_to_x_off: &[usize],
    u_in_to_x: &[Composed],
    i: usize,
    perf_up: &mut [f64],
    perf_down: &mut [f64],
) {
    let u = up[i];
    let d_u = g.out_arcs(junction[u as usize]).len();
    let xu_out = &x_to_u_out[x_to_u_off[i]..x_to_u_off[i + 1]];
    let ux_in = &u_in_to_x[u_in_to_x_off[i]..u_in_to_x_off[i + 1]];
    let off_i = arc_off[i];

    let ups_u = h.up(u);
    let lo_u = h.up_first[u as usize] as usize;
    let mut k = 0usize;

    for (j, &v) in up.iter().enumerate().skip(i + 1) {
        let xv_out = &x_to_u_out[x_to_u_off[j]..x_to_u_off[j + 1]];
        let vx_in = &u_in_to_x[u_in_to_x_off[j]..u_in_to_x_off[j + 1]];
        if xu_out.is_empty() && ux_in.is_empty() && xv_out.is_empty() && vx_in.is_empty() {
            continue;
        }
        k += ups_u[k..].partition_point(|&t| t < v);
        if k >= ups_u.len() || ups_u[k] != v {
            continue;
        }
        let uv = lo_u + k;
        let w_uv = get_span(perf_up_arena, basic_up_arena, perf_up_span[uv]);
        let w_vu = get_span(perf_down_arena, basic_down_arena, perf_down_span[uv]);
        let d_v = g.out_arcs(junction[v as usize]).len();
        let off_j = arc_off[j];

        // 1. x -> u -> v into perf_up[j]
        if !xu_out.is_empty() && !w_uv.is_empty() {
            let dst = &mut perf_up[off_j..off_j + d_x * d_v];
            for &c in xu_out {
                let base = c.outer as usize * d_v;
                for &e in w_uv {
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
        // 2. v -> u -> x into perf_down[j]
        if !w_vu.is_empty() && !ux_in.is_empty() {
            let dst = &mut perf_down[off_j..off_j + d_v * d_x];
            for &e in w_vu {
                let base = e.a as usize * d_x;
                let w1 = f64::from(e.w);
                for &c in ux_in {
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
        // 3. x -> v -> u into perf_up[i]
        if !xv_out.is_empty() && !w_vu.is_empty() {
            let dst = &mut perf_up[off_i..off_i + d_x * d_u];
            for &c in xv_out {
                let base = c.outer as usize * d_u;
                for &e in w_vu {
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
        // 4. u -> v -> x into perf_down[i]
        if !w_uv.is_empty() && !vx_in.is_empty() {
            let dst = &mut perf_down[off_i..off_i + d_u * d_x];
            for &e in w_uv {
                let base = e.a as usize * d_x;
                let w1 = f64::from(e.w);
                for &c in vx_in {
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
    }
}

#[allow(clippy::too_many_arguments)]
fn customize_node_top_down(
    g: &Graph,
    m: &Metric,
    dir_weights: &[f32],
    h: &Hierarchy,
    junction: &[u32],
    basic_up_arena: &PagedArena<Entry>,
    basic_down_arena: &PagedArena<Entry>,
    basic_up_span: &[u64],
    basic_down_span: &[u64],
    perf_up_arena: &PagedArena<Entry>,
    perf_down_arena: &PagedArena<Entry>,
    perf_up_span: &[u64],
    perf_down_span: &[u64],
    loop_arena: &PagedArena<LoopEntry>,
    loop_span: &[u64],
    x: u32,
    sc: &mut TopScratch,
) -> NodeTopOut {
    let up = h.up(x);
    let du = up.len();
    if du < 2 {
        return NodeTopOut {
            x,
            unchanged: true,
            pruned_entries: 0,
            pruned_dirs: 0,
            perf_up_off: Vec::new(),
            perf_up_entries: Vec::new(),
            perf_down_off: Vec::new(),
            perf_down_entries: Vec::new(),
            kept_up_off: Vec::new(),
            kept_up_entries: Vec::new(),
            kept_down_off: Vec::new(),
            kept_down_entries: Vec::new(),
        };
    }

    let lo = h.up_first[x as usize] as usize;
    let v_x = junction[x as usize];
    let d_x = g.out_arcs(v_x).len();

    sc.arc_off.clear();
    sc.t_ups_off.clear();
    sc.t_ups.clear();
    sc.x_to_u_off.clear();
    sc.x_to_u_out.clear();
    sc.u_in_to_x_off.clear();
    sc.u_in_to_x.clear();

    let mut total_cells = 0usize;
    for (i, &u) in up.iter().enumerate() {
        let v_u = junction[u as usize];
        let d_u = g.out_arcs(v_u).len();
        sc.arc_off.push(total_cells);
        total_cells += d_x * d_u;

        sc.t_ups_off.push(sc.t_ups.len());
        fill_closed_turns(g, m, dir_weights, loop_arena.get(loop_span[u as usize]), v_u, &mut sc.tmp_t, &mut sc.turns);
        sc.t_ups.extend_from_slice(&sc.tmp_t);

        let w_xu = basic_up_arena.get(basic_up_span[lo + i]);
        let w_ux = basic_down_arena.get(basic_down_span[lo + i]);
        compose_with_turn(w_xu, w_ux, &sc.tmp_t, d_u, d_x, &mut sc.tmp_xu, &mut sc.tmp_ux);
        sc.x_to_u_off.push(sc.x_to_u_out.len());
        sc.x_to_u_out.extend_from_slice(&sc.tmp_xu);
        sc.u_in_to_x_off.push(sc.u_in_to_x.len());
        sc.u_in_to_x.extend_from_slice(&sc.tmp_ux);
    }
    sc.arc_off.push(total_cells);
    sc.t_ups_off.push(sc.t_ups.len());
    sc.x_to_u_off.push(sc.x_to_u_out.len());
    sc.u_in_to_x_off.push(sc.u_in_to_x.len());

    sc.perf_up.clear();
    sc.perf_up.resize(total_cells, f64::INFINITY);
    sc.perf_down.clear();
    sc.perf_down.resize(total_cells, f64::INFINITY);

    for (i, &u) in up.iter().enumerate() {
        let d_u = g.out_arcs(junction[u as usize]).len();
        let off = sc.arc_off[i];
        for &e in basic_up_arena.get(basic_up_span[lo + i]) {
            sc.perf_up[off + e.a as usize * d_u + e.b as usize] = f64::from(e.w);
        }
        for &e in basic_down_arena.get(basic_down_span[lo + i]) {
            sc.perf_down[off + e.a as usize * d_x + e.b as usize] = f64::from(e.w);
        }
    }

    if du * (du - 1) / 2 >= HEAVY_TRIANGLES {
        let arc_off = &sc.arc_off;
        let x_to_u_off = &sc.x_to_u_off;
        let x_to_u_out = &sc.x_to_u_out;
        let u_in_to_x_off = &sc.u_in_to_x_off;
        let u_in_to_x = &sc.u_in_to_x;
        let (p_up, p_down) = (0..du - 1)
            .into_par_iter()
            .with_min_len(16)
            .fold(
                || (vec![f64::INFINITY; total_cells], vec![f64::INFINITY; total_cells]),
                |(mut o_up, mut o_down), i| {
                    pull_upper_pair(
                        h,
                        junction,
                        g,
                        basic_up_arena,
                        basic_down_arena,
                        perf_up_arena,
                        perf_down_arena,
                        perf_up_span,
                        perf_down_span,
                        up,
                        d_x,
                        arc_off,
                        x_to_u_off,
                        x_to_u_out,
                        u_in_to_x_off,
                        u_in_to_x,
                        i,
                        &mut o_up,
                        &mut o_down,
                    );
                    (o_up, o_down)
                },
            )
            .reduce(
                || (vec![f64::INFINITY; total_cells], vec![f64::INFINITY; total_cells]),
                |(mut au, mut ad), (bu, bd)| {
                    for (a, b) in au.iter_mut().zip(&bu) {
                        *a = a.min(*b);
                    }
                    for (a, b) in ad.iter_mut().zip(&bd) {
                        *a = a.min(*b);
                    }
                    (au, ad)
                },
            );
        for (a, b) in sc.perf_up.iter_mut().zip(&p_up) {
            *a = a.min(*b);
        }
        for (a, b) in sc.perf_down.iter_mut().zip(&p_down) {
            *a = a.min(*b);
        }
    } else {
        for i in 0..du - 1 {
            pull_upper_pair(
                h,
                junction,
                g,
                basic_up_arena,
                basic_down_arena,
                perf_up_arena,
                perf_down_arena,
                perf_up_span,
                perf_down_span,
                up,
                d_x,
                &sc.arc_off,
                &sc.x_to_u_off,
                &sc.x_to_u_out,
                &sc.u_in_to_x_off,
                &sc.u_in_to_x,
                i,
                &mut sc.perf_up,
                &mut sc.perf_down,
            );
        }
    }

    fill_closed_turns(g, m, dir_weights, loop_arena.get(loop_span[x as usize]), v_x, &mut sc.t_x, &mut sc.turns);

    let mut perf_up_off = Vec::with_capacity(du + 1);
    let mut perf_down_off = Vec::with_capacity(du + 1);
    let mut perf_up_entries = Vec::with_capacity(du * 2);
    let mut perf_down_entries = Vec::with_capacity(du * 2);
    let mut kept_up_off = Vec::with_capacity(du + 1);
    let mut kept_down_off = Vec::with_capacity(du + 1);
    let mut kept_up_entries = Vec::with_capacity(du * 2);
    let mut kept_down_entries = Vec::with_capacity(du * 2);
    perf_up_off.push(0u32);
    perf_down_off.push(0u32);
    kept_up_off.push(0u32);
    kept_down_off.push(0u32);

    let mut pruned_entries = 0u64;
    let mut pruned_dirs = 0u64;

    for (i, &u) in up.iter().enumerate() {
        let d_u = g.out_arcs(junction[u as usize]).len();
        let off = sc.arc_off[i];
        let t_u = &sc.t_ups[sc.t_ups_off[i]..sc.t_ups_off[i + 1]];
        let pu_mat = &sc.perf_up[off..off + d_x * d_u];
        let pd_mat = &sc.perf_down[off..off + d_u * d_x];

        prune_local(pu_mat, d_x, d_u, &sc.t_x, Some(t_u), &mut sc.prune_sc, &mut perf_up_entries);
        prune_local(pd_mat, d_u, d_x, t_u, Some(&sc.t_x), &mut sc.prune_sc, &mut perf_down_entries);

        let bu = basic_up_arena.get(basic_up_span[lo + i]);
        let bd = basic_down_arena.get(basic_down_span[lo + i]);
        let (de_u, dd_u) = filter_basic_against_perfect(bu, pu_mat, d_x, d_u, &sc.t_x, t_u, &mut sc.a_pb, &mut sc.m_perf, &mut kept_up_entries);
        let (de_d, dd_d) = filter_basic_against_perfect(bd, pd_mat, d_u, d_x, t_u, &sc.t_x, &mut sc.a_pb, &mut sc.m_perf, &mut kept_down_entries);
        pruned_entries += de_u + de_d;
        pruned_dirs += dd_u + dd_d;

        perf_up_off.push(perf_up_entries.len() as u32);
        perf_down_off.push(perf_down_entries.len() as u32);
        kept_up_off.push(kept_up_entries.len() as u32);
        kept_down_off.push(kept_down_entries.len() as u32);
    }

    NodeTopOut {
        x,
        unchanged: false,
        pruned_entries,
        pruned_dirs,
        perf_up_off,
        perf_up_entries,
        perf_down_off,
        perf_down_entries,
        kept_up_off,
        kept_up_entries,
        kept_down_off,
        kept_down_entries,
    }
}
