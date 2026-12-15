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

use super::super::customize::{HEAVY_TRIANGLES, TopologyPrep};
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

/// Shared read-only context for Phase-2 top-down perfect customization.
#[derive(Clone, Copy)]
struct TopDownCtx<'a, 'g> {
    base: CustomizeCtx<'a, 'g>,
    perf_up_arena: &'a PagedArena<Entry>,
    perf_down_arena: &'a PagedArena<Entry>,
    perf_up_span: &'a [u64],
    perf_down_span: &'a [u64],
    pin_up: &'a PinBits,
    pin_down: &'a PinBits,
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
    let (
        basic_up_arena,
        basic_down_arena,
        final_up_arena,
        final_down_arena,
        basic_up_span,
        basic_down_span,
        loop_arena,
        loop_span,
        pruned_entries,
        pruned_dirs,
        bottom_s,
        perfect_s,
    ) = {
        let owned_prep;
        let prep = match prep {
            Some(p) => p,
            None => {
                owned_prep = TopologyPrep::new(h);
                &owned_prep
            }
        };
        assert_eq!(prep.junction.len(), n, "topology prep size mismatch");
        assert_eq!(prep.level_items.len(), n, "topology prep level items mismatch");
        assert!(
            !prep.level_first.is_empty() && prep.level_first[0] == 0 && *prep.level_first.last().unwrap() as usize == n,
            "topology prep level bounds mismatch"
        );
        let junction = &prep.junction;
        let first = &prep.level_first;
        let items = &prep.level_items;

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
                let level_out: Vec<NodeBottomOut> = {
                    let ctx = CustomizeCtx {
                        g,
                        m: &m,
                        dir_weights: &dir_weights,
                        h,
                        down,
                        junction,
                        basic_up_arena: &basic_up_arena,
                        basic_down_arena: &basic_down_arena,
                        basic_up_span: &basic_up_span,
                        basic_down_span: &basic_down_span,
                        loop_arena: &loop_arena,
                        loop_span: &loop_span,
                    };
                    batch
                        .par_iter()
                        .map_init(BottomScratch::default, |sc, &x| ctx.customize_node_bottom_up(x, sc))
                        .collect()
                };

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
            let mut pin_up = PinBits::for_arena(&basic_up_arena);
            let mut pin_down = PinBits::for_arena(&basic_down_arena);

            for l in (0..first.len() - 1).rev() {
                if stop() {
                    return None;
                }
                let level = &items[first[l] as usize..first[l + 1] as usize];
                for batch in level.chunks(LEVEL_BATCH) {
                    let level_out: Vec<NodeTopOut> = {
                        let ctx = TopDownCtx {
                            base: CustomizeCtx {
                                g,
                                m: &m,
                                dir_weights: &dir_weights,
                                h,
                                down,
                                junction,
                                basic_up_arena: &basic_up_arena,
                                basic_down_arena: &basic_down_arena,
                                basic_up_span: &basic_up_span,
                                basic_down_span: &basic_down_span,
                                loop_arena: &loop_arena,
                                loop_span: &loop_span,
                            },
                            perf_up_arena: &perf_up_arena,
                            perf_down_arena: &perf_down_arena,
                            perf_up_span: &perf_up_span,
                            perf_down_span: &perf_down_span,
                            pin_up: &pin_up,
                            pin_down: &pin_down,
                        };
                        batch
                            .par_iter()
                            .map_init(TopScratch::default, |sc, &x| ctx.customize_node_top_down(x, sc))
                            .collect()
                    };

                    for out in level_out {
                        let x = out.x;
                        let lo = h.up_first[x as usize] as usize;
                        let du = h.up_first[x as usize + 1] as usize - lo;
                        pruned_entries += out.pruned_entries;
                        pruned_dirs += out.pruned_dirs;
                        for (span, idx) in out.pins_up {
                            pin_up.pin(span, idx as usize);
                        }
                        for (span, idx) in out.pins_down {
                            pin_down.pin(span, idx as usize);
                        }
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
        (
            basic_up_arena,
            basic_down_arena,
            final_up_arena,
            final_down_arena,
            basic_up_span,
            basic_down_span,
            loop_arena,
            loop_span,
            pruned_entries,
            pruned_dirs,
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
            let ue = get_span(&basic_up_arena, &final_up_arena, basic_up_span[a]);
            let de = get_span(&basic_down_arena, &final_down_arena, basic_down_span[a]);

            packed_up.push(a, ue, &mut counts);
            packed_down.push(a, de, &mut counts);
        }
        up_node_first.push(u32::try_from(packed_up.weights.len()).expect("more than 4 G upward turn-table entries"));
        down_node_first.push(u32::try_from(packed_down.weights.len()).expect("more than 4 G downward turn-table entries"));
    }
    drop((
        basic_up_arena,
        basic_down_arena,
        final_up_arena,
        final_down_arena,
        basic_up_span,
        basic_down_span,
    ));
    counts.up_entries = packed_up.weights.len() as u64;
    counts.down_entries = packed_down.weights.len() as u64;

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
    finite_bi: Vec<usize>,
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

struct LowerPullBufs<'a> {
    own_up: &'a mut [f64],
    own_down: &'a mut [f64],
    loop_ex: &'a mut [f64],
    t_z: &'a mut Vec<f64>,
    turns: &'a mut Vec<f32>,
    x_to_z_out: &'a mut Vec<Composed>,
    z_in_to_x: &'a mut Vec<Composed>,
}

impl CustomizeCtx<'_, '_> {
    /// Pulls all lower triangles through one lower neighbor `z` of `x` (arc `zx`),
    /// and updates `loop_ex` for the excursion `x -> z -> x`.
    fn pull_lower_neighbor(&self, up: &[u32], d_x: usize, arc_off: &[usize], z: u32, zx: u32, bufs: &mut LowerPullBufs<'_>) {
        let w_xz = self.basic_down_arena.get(self.basic_down_span[zx as usize]);
        let w_zx = self.basic_up_arena.get(self.basic_up_span[zx as usize]);
        if w_xz.is_empty() && w_zx.is_empty() {
            return;
        }
        let v_z = self.junction[z as usize];
        let d_z = self.g.out_arcs(v_z).len();
        fill_closed_turns(
            self.g,
            self.m,
            self.dir_weights,
            self.loop_arena.get(self.loop_span[z as usize]),
            v_z,
            bufs.t_z,
            bufs.turns,
        );
        compose_with_turn(w_xz, w_zx, bufs.t_z, d_z, d_x, bufs.x_to_z_out, bufs.z_in_to_x);

        // Lower excursion `x -> z -> x`: `(q', q_z) in x_to_z_out` + `(q_z, p') in w_zx`.
        if !bufs.x_to_z_out.is_empty() && !w_zx.is_empty() {
            for &c in bufs.x_to_z_out.iter() {
                let base = c.outer as usize * d_x;
                for &e in w_zx {
                    if e.a == c.mid {
                        let cand = c.w + f64::from(e.w);
                        let idx = base + e.b as usize;
                        if cand < bufs.loop_ex[idx] {
                            bufs.loop_ex[idx] = cand;
                        }
                    }
                }
            }
        }

        if bufs.x_to_z_out.is_empty() && bufs.z_in_to_x.is_empty() {
            return;
        }
        let end = self.h.up_first[z as usize + 1] as usize;
        let mut k = 0usize;
        for zy in zx as usize + 1..end {
            let y = self.h.up_head[zy];
            k += up[k..].partition_point(|&t| t < y);
            if k >= up.len() || up[k] != y {
                continue;
            }
            let d_y = self.g.out_arcs(self.junction[y as usize]).len();
            let off = arc_off[k];
            if !bufs.x_to_z_out.is_empty() {
                let w_zy = self.basic_up_arena.get(self.basic_up_span[zy]);
                if !w_zy.is_empty() {
                    let dst = &mut bufs.own_up[off..off + d_x * d_y];
                    for &c in bufs.x_to_z_out.iter() {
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
            if !bufs.z_in_to_x.is_empty() {
                let w_yz = self.basic_down_arena.get(self.basic_down_span[zy]);
                if !w_yz.is_empty() {
                    let dst = &mut bufs.own_down[off..off + d_y * d_x];
                    for &e in w_yz {
                        let base = e.a as usize * d_x;
                        let w1 = f64::from(e.w);
                        for &c in bufs.z_in_to_x.iter() {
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

impl CustomizeCtx<'_, '_> {
    fn customize_node_bottom_up(&self, x: u32, sc: &mut BottomScratch) -> NodeBottomOut {
        let v_x = self.junction[x as usize];
        let arcs_x = self.g.out_arcs(v_x);
        let d_x = arcs_x.len();
        let up = self.h.up(x);
        let du = up.len();

        sc.arc_off.clear();
        sc.arc_off.reserve(du + 1);
        let mut total_cells = 0usize;
        for &y in up {
            sc.arc_off.push(total_cells);
            total_cells += d_x * self.g.out_arcs(self.junction[y as usize]).len();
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
            let head_v = self.g.head(de);
            if head_v == v_x {
                let w = self.dir_weights[de as usize];
                if w.is_finite() {
                    // Self-loop stretch `de` leaves on port `a` and arrives on port `p` where `arcs_x[p] == de ^ 1`.
                    if let Some(p) = arcs_x.iter().position(|&other| other == de ^ 1) {
                        let idx = a * d_x + p;
                        sc.loop_ex[idx] = sc.loop_ex[idx].min(f64::from(w));
                    }
                }
                continue;
            }
            let r = self.h.rank[head_v as usize];
            if r > x {
                let i = up.binary_search(&r).expect("stretch missing from hierarchy");
                let arcs_y = self.g.out_arcs(head_v);
                let d_y = arcs_y.len();
                let b = arcs_y.iter().position(|&other| other == de ^ 1).expect("reverse arc missing");
                let off = sc.arc_off[i];
                let wf = self.dir_weights[de as usize];
                if wf.is_finite() {
                    let idx = off + a * d_y + b;
                    sc.own_up[idx] = sc.own_up[idx].min(f64::from(wf));
                }
                let wb = self.dir_weights[(de ^ 1) as usize];
                if wb.is_finite() {
                    let idx = off + b * d_x + a;
                    sc.own_down[idx] = sc.own_down[idx].min(f64::from(wb));
                }
            }
        }

        // Pull lower triangles `x -> z -> y`, `y -> z -> x`, and excursions `x -> z -> x`.
        let (dl, dh) = (self.down.first[x as usize] as usize, self.down.first[x as usize + 1] as usize);
        let work: usize = if dh - dl < HEAVY_ARCS {
            0
        } else {
            (dl..dh)
                .map(|i| self.h.up_first[self.down.head[i] as usize + 1] as usize - self.down.arc[i] as usize - 1)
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
                        let mut bufs = LowerPullBufs {
                            own_up: &mut o_up,
                            own_down: &mut o_down,
                            loop_ex: &mut l_ex,
                            t_z: &mut t_z,
                            turns: &mut turns,
                            x_to_z_out: &mut xz_out,
                            z_in_to_x: &mut zx_in,
                        };
                        self.pull_lower_neighbor(up, d_x, arc_off, self.down.head[i], self.down.arc[i], &mut bufs);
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
            let arc_off = &sc.arc_off;
            let mut bufs = LowerPullBufs {
                own_up: &mut sc.own_up,
                own_down: &mut sc.own_down,
                loop_ex: &mut sc.loop_ex,
                t_z: &mut sc.t_z,
                turns: &mut sc.turns,
                x_to_z_out: &mut sc.x_to_z_out,
                z_in_to_x: &mut sc.z_in_to_x,
            };
            for i in dl..dh {
                self.pull_lower_neighbor(up, d_x, arc_off, self.down.head[i], self.down.arc[i], &mut bufs);
            }
        }

        // Compute raw `T_x` and close it with `loop_ex` into `T^*_x`.
        fill_raw_turns(self.g, self.m, self.dir_weights, v_x, &mut sc.t_x_raw, &mut sc.turns);
        let loops = close_turn_table(&sc.t_x_raw, &sc.loop_ex, d_x, &mut sc.t_x_star, &mut sc.step_mat);

        // Locally dominance-prune each arc direction.
        let mut up_off = Vec::with_capacity(du + 1);
        let mut down_off = Vec::with_capacity(du + 1);
        let mut up_entries = Vec::with_capacity(du * 2);
        let mut down_entries = Vec::with_capacity(du * 2);
        up_off.push(0u32);
        down_off.push(0u32);

        for (i, &y) in up.iter().enumerate() {
            let v_y = self.junction[y as usize];
            let d_y = self.g.out_arcs(v_y).len();
            let off = sc.arc_off[i];
            let up_mat = &sc.own_up[off..off + d_x * d_y];
            let down_mat = &sc.own_down[off..off + d_y * d_x];

            let up_fin = up_mat.iter().filter(|w| w.is_finite()).count();
            let down_fin = down_mat.iter().filter(|w| w.is_finite()).count();
            let need_ty = up_fin >= 2 || down_fin >= 1;
            if need_ty {
                fill_raw_turns(self.g, self.m, self.dir_weights, v_y, &mut sc.t_y, &mut sc.turns);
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
}

#[derive(Clone, Copy)]
struct NeedWitness {
    a: u16,
    b: u16,
    pin_thresh: f64,
}

#[derive(Clone, Copy)]
struct WitnessPick {
    hit: bool,
    cand: f64,
    z: u32,
    arc_down: u32,
    idx_down: u16,
    arc_up: u32,
    idx_up: u16,
}

impl WitnessPick {
    const NONE: Self = Self {
        hit: false,
        cand: f64::INFINITY,
        z: 0,
        arc_down: 0,
        idx_down: 0,
        arc_up: 0,
        idx_up: 0,
    };

    #[inline(always)]
    fn is_valid(&self) -> bool {
        self.cand.is_finite()
    }

    /// Deterministic witness order matching `unpack_shortcut`'s reverse-`z` scan:
    /// any `hit` (`cand <= pin_thresh`) beats a non-hit; among hits, higher `z`
    /// wins (then smaller `(idx_down, idx_up)`); among non-hits, smaller `cand`
    /// wins (then higher `z`, then smaller `(idx_down, idx_up)`).
    #[inline]
    fn prefer(self, other: Self) -> Self {
        if !other.is_valid() {
            return self;
        }
        if !self.is_valid() {
            return other;
        }
        let tie_other_wins = (other.z, std::cmp::Reverse((other.idx_down, other.idx_up))) > (self.z, std::cmp::Reverse((self.idx_down, self.idx_up)));
        match (self.hit, other.hit) {
            (true, false) => self,
            (false, true) => other,
            (true, true) => {
                if tie_other_wins {
                    other
                } else {
                    self
                }
            }
            (false, false) => match other.cand.total_cmp(&self.cand) {
                std::cmp::Ordering::Less => other,
                std::cmp::Ordering::Greater => self,
                std::cmp::Ordering::Equal => {
                    if tie_other_wins {
                        other
                    } else {
                        self
                    }
                }
            },
        }
    }
}

#[derive(Clone, Copy)]
enum LoopPinWit {
    None,
    SelfLoop,
    Excursion { zx: u32, idx_down: u16, idx_up: u16 },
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
    // Witness-pinning scratch buffers.
    need_up_off: Vec<usize>,
    need_up: Vec<NeedWitness>,
    need_down_off: Vec<usize>,
    need_down: Vec<NeedWitness>,
    best_up: Vec<WitnessPick>,
    best_down: Vec<WitnessPick>,
    rem_up: Vec<u32>,
    rem_down: Vec<u32>,
    loop_cost: Vec<f64>,
    loop_wit: Vec<LoopPinWit>,
    loop_dist: Vec<(f64, u32)>,
    loop_prev: Vec<usize>,
    loop_visited: Vec<bool>,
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
    pins_up: Vec<(u64, u16)>,
    pins_down: Vec<(u64, u16)>,
}

struct PerfectMat<'a> {
    mat: &'a [f64],
    d_u: usize,
    d_v: usize,
    t_u: &'a [f64],
    t_v: &'a [f64],
}

/// Filters `basic` entries against exact `perf.mat` under `(perf.t_u, perf.t_v)` with
/// strict tolerance `PERFECT_EPS_REL`, unconditionally retaining any entry
/// pinned as a lower witness by a higher surviving shortcut or loop override.
fn filter_basic_against_perfect(
    basic: &[Entry],
    span: u64,
    pins: &PinBits,
    perf: &PerfectMat<'_>,
    a_pb: &mut Vec<f64>,
    m_perf: &mut Vec<f64>,
    out: &mut Vec<Entry>,
) -> (u64, u64) {
    if basic.is_empty() {
        return (0, 0);
    }
    let (d_u, d_v, t_u, t_v) = (perf.d_u, perf.d_v, perf.t_u, perf.t_v);
    // Compute `M_perf[p, q] = min_{a, b} (t_u[p, a] + perf.mat[a, b] + t_v[b, q])`.
    m_perf.clear();
    m_perf.resize(d_u * d_v, f64::INFINITY);
    // Factor via `A[p, b] = min_a (t_u[p, a] + perf.mat[a, b])`.
    a_pb.clear();
    a_pb.resize(d_u * d_v, f64::INFINITY);
    for a in 0..d_u {
        let p_row = &perf.mat[a * d_v..(a + 1) * d_v];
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
    for (idx, &e) in basic.iter().enumerate() {
        if pins.is_pinned(span, idx) {
            out.push(e);
            continue;
        }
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

struct UpperComposed<'a> {
    arc_off: &'a [usize],
    x_to_u_off: &'a [usize],
    x_to_u_out: &'a [Composed],
    u_in_to_x_off: &'a [usize],
    u_in_to_x: &'a [Composed],
}

impl TopDownCtx<'_, '_> {
    fn pull_upper_pair(&self, up: &[u32], d_x: usize, comp: &UpperComposed<'_>, i: usize, perf_up: &mut [f64], perf_down: &mut [f64]) {
        let u = up[i];
        let d_u = self.base.g.out_arcs(self.base.junction[u as usize]).len();
        let xu_out = &comp.x_to_u_out[comp.x_to_u_off[i]..comp.x_to_u_off[i + 1]];
        let ux_in = &comp.u_in_to_x[comp.u_in_to_x_off[i]..comp.u_in_to_x_off[i + 1]];
        let off_i = comp.arc_off[i];

        let ups_u = self.base.h.up(u);
        let lo_u = self.base.h.up_first[u as usize] as usize;
        let mut k = 0usize;

        for (j, &v) in up.iter().enumerate().skip(i + 1) {
            let xv_out = &comp.x_to_u_out[comp.x_to_u_off[j]..comp.x_to_u_off[j + 1]];
            let vx_in = &comp.u_in_to_x[comp.u_in_to_x_off[j]..comp.u_in_to_x_off[j + 1]];
            if xu_out.is_empty() && ux_in.is_empty() && xv_out.is_empty() && vx_in.is_empty() {
                continue;
            }
            k += ups_u[k..].partition_point(|&t| t < v);
            if k >= ups_u.len() || ups_u[k] != v {
                continue;
            }
            let uv = lo_u + k;
            let w_uv = get_span(self.perf_up_arena, self.base.basic_up_arena, self.perf_up_span[uv]);
            let w_vu = get_span(self.perf_down_arena, self.base.basic_down_arena, self.perf_down_span[uv]);
            let d_v = self.base.g.out_arcs(self.base.junction[v as usize]).len();
            let off_j = comp.arc_off[j];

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
}

struct WitnessNeeds<'a> {
    up: &'a [u32],
    up_off: &'a [usize],
    up_items: &'a [NeedWitness],
    down_off: &'a [usize],
    down_items: &'a [NeedWitness],
}

struct WitnessScanBufs<'a> {
    best_up: &'a mut [WitnessPick],
    best_down: &'a mut [WitnessPick],
    rem: Option<(&'a mut [u32], &'a mut [u32], &'a mut usize)>,
    t_z: &'a mut Vec<f64>,
    turns: &'a mut Vec<f32>,
}

#[derive(Clone, Copy)]
struct KeptArcEntries<'a> {
    up_off: &'a [u32],
    up_entries: &'a [Entry],
    down_off: &'a [u32],
    down_entries: &'a [Entry],
}

impl CustomizeCtx<'_, '_> {
    /// Scans one lower neighbor `z` of `x` (arc `zx`) to update witness picks for
    /// surviving non-direct shortcuts on `x -> y` (`need_up`) and `y -> x` (`need_down`).
    fn scan_witness_neighbor(&self, needs: &WitnessNeeds<'_>, z: u32, zx: u32, bufs: &mut WitnessScanBufs<'_>) {
        let w_xz = self.basic_down_arena.get(self.basic_down_span[zx as usize]);
        let w_zx = self.basic_up_arena.get(self.basic_up_span[zx as usize]);
        if w_xz.is_empty() && w_zx.is_empty() {
            return;
        }
        let end = self.h.up_first[z as usize + 1] as usize;
        let mut k = 0usize;
        let mut t_z_ready = false;
        let v_z = self.junction[z as usize];
        let d_z = self.g.out_arcs(v_z).len();

        for zy in zx as usize + 1..end {
            let y = self.h.up_head[zy];
            k += needs.up[k..].partition_point(|&t| t < y);
            if k >= needs.up.len() || needs.up[k] != y {
                continue;
            }
            let u_lo = needs.up_off[k];
            let u_hi = needs.up_off[k + 1];
            let d_lo = needs.down_off[k];
            let d_hi = needs.down_off[k + 1];
            let want_u = u_lo < u_hi && !w_xz.is_empty() && bufs.rem.as_ref().is_none_or(|r| r.0[k] > 0);
            let want_d = d_lo < d_hi && !w_zx.is_empty() && bufs.rem.as_ref().is_none_or(|r| r.1[k] > 0);
            if !want_u && !want_d {
                continue;
            }
            let w_zy = if want_u { self.basic_up_arena.get(self.basic_up_span[zy]) } else { &[] };
            let w_yz = if want_d { self.basic_down_arena.get(self.basic_down_span[zy]) } else { &[] };
            if w_zy.is_empty() && w_yz.is_empty() {
                continue;
            }
            if !t_z_ready {
                fill_closed_turns(
                    self.g,
                    self.m,
                    self.dir_weights,
                    self.loop_arena.get(self.loop_span[z as usize]),
                    v_z,
                    bufs.t_z,
                    bufs.turns,
                );
                t_z_ready = true;
            }
            if !w_zy.is_empty() {
                for ni in u_lo..u_hi {
                    if bufs.best_up[ni].hit && bufs.best_up[ni].z >= z {
                        continue;
                    }
                    let need = needs.up_items[ni];
                    'pair_u: for (i1, &e1) in w_xz.iter().enumerate() {
                        if e1.a != need.a {
                            continue;
                        }
                        let w1 = f64::from(e1.w);
                        if w1 > need.pin_thresh && w1 >= bufs.best_up[ni].cand {
                            continue;
                        }
                        let row_t = &bufs.t_z[e1.b as usize * d_z..(e1.b as usize + 1) * d_z];
                        for (i2, &e2) in w_zy.iter().enumerate() {
                            if e2.b != need.b {
                                continue;
                            }
                            let sum_w = w1 + f64::from(e2.w);
                            if sum_w > need.pin_thresh && sum_w >= bufs.best_up[ni].cand {
                                continue;
                            }
                            let t = row_t[e2.a as usize];
                            if !t.is_finite() {
                                continue;
                            }
                            let cand = sum_w + t;
                            let hit = cand <= need.pin_thresh;
                            let pick = WitnessPick {
                                hit,
                                cand,
                                z,
                                arc_down: zx,
                                idx_down: i1 as u16,
                                arc_up: zy as u32,
                                idx_up: i2 as u16,
                            };
                            let was_hit = bufs.best_up[ni].hit;
                            bufs.best_up[ni] = bufs.best_up[ni].prefer(pick);
                            if hit {
                                if !was_hit && let Some(ref mut r) = bufs.rem {
                                    r.0[k] -= 1;
                                    *r.2 -= 1;
                                }
                                break 'pair_u;
                            }
                        }
                    }
                }
            }
            if !w_yz.is_empty() {
                for ni in d_lo..d_hi {
                    if bufs.best_down[ni].hit && bufs.best_down[ni].z >= z {
                        continue;
                    }
                    let need = needs.down_items[ni];
                    'pair_d: for (i1, &e1) in w_yz.iter().enumerate() {
                        if e1.a != need.a {
                            continue;
                        }
                        let w1 = f64::from(e1.w);
                        if w1 > need.pin_thresh && w1 >= bufs.best_down[ni].cand {
                            continue;
                        }
                        let row_t = &bufs.t_z[e1.b as usize * d_z..(e1.b as usize + 1) * d_z];
                        for (i2, &e2) in w_zx.iter().enumerate() {
                            if e2.b != need.b {
                                continue;
                            }
                            let sum_w = w1 + f64::from(e2.w);
                            if sum_w > need.pin_thresh && sum_w >= bufs.best_down[ni].cand {
                                continue;
                            }
                            let t = row_t[e2.a as usize];
                            if !t.is_finite() {
                                continue;
                            }
                            let cand = sum_w + t;
                            let hit = cand <= need.pin_thresh;
                            let pick = WitnessPick {
                                hit,
                                cand,
                                z,
                                arc_down: zy as u32,
                                idx_down: i1 as u16,
                                arc_up: zx,
                                idx_up: i2 as u16,
                            };
                            let was_hit = bufs.best_down[ni].hit;
                            bufs.best_down[ni] = bufs.best_down[ni].prefer(pick);
                            if hit {
                                if !was_hit && let Some(ref mut r) = bufs.rem {
                                    r.1[k] -= 1;
                                    *r.2 -= 1;
                                }
                                break 'pair_d;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Pins one exact lower-triangle witness `(basic_down[zx], basic_up[zy])` for every
    /// surviving non-direct entry on `x`'s upward and downward arcs, guaranteeing Phase 2
    /// never deletes a lower witness required by `unpack_shortcut`. `kept == None` reads
    /// the unchanged Phase-1 basic slices directly.
    fn pin_shortcut_witnesses(
        &self,
        x: u32,
        kept: Option<KeptArcEntries<'_>>,
        sc: &mut TopScratch,
        pins_up: &mut Vec<(u64, u16)>,
        pins_down: &mut Vec<(u64, u16)>,
    ) {
        let up = self.h.up(x);
        let du = up.len();
        if du == 0 {
            return;
        }
        let lo = self.h.up_first[x as usize] as usize;
        let arcs_x = self.g.out_arcs(self.junction[x as usize]);

        sc.need_up_off.clear();
        sc.need_up.clear();
        sc.need_down_off.clear();
        sc.need_down.clear();
        sc.rem_up.clear();
        sc.rem_down.clear();
        sc.need_up_off.reserve(du + 1);
        sc.need_down_off.reserve(du + 1);

        for (i, &u) in up.iter().enumerate() {
            let arcs_u = self.g.out_arcs(self.junction[u as usize]);
            sc.need_up_off.push(sc.need_up.len());
            let u_slice = match kept {
                None => self.basic_up_arena.get(self.basic_up_span[lo + i]),
                Some(k) => &k.up_entries[k.up_off[i] as usize..k.up_off[i + 1] as usize],
            };
            let u_start = sc.need_up.len();
            for &e in u_slice {
                let thresh = pin_thresh(e.w);
                let first_de = arcs_x[e.a as usize];
                let last_de = arcs_u[e.b as usize] ^ 1;
                if first_de == last_de && self.dir_weights[first_de as usize].is_finite() && f64::from(self.dir_weights[first_de as usize]) <= thresh {
                    continue;
                }
                sc.need_up.push(NeedWitness {
                    a: e.a,
                    b: e.b,
                    pin_thresh: thresh,
                });
            }
            sc.rem_up.push((sc.need_up.len() - u_start) as u32);

            sc.need_down_off.push(sc.need_down.len());
            let d_slice = match kept {
                None => self.basic_down_arena.get(self.basic_down_span[lo + i]),
                Some(k) => &k.down_entries[k.down_off[i] as usize..k.down_off[i + 1] as usize],
            };
            let d_start = sc.need_down.len();
            for &e in d_slice {
                let thresh = pin_thresh(e.w);
                let first_de = arcs_u[e.a as usize];
                let last_de = arcs_x[e.b as usize] ^ 1;
                if first_de == last_de && self.dir_weights[first_de as usize].is_finite() && f64::from(self.dir_weights[first_de as usize]) <= thresh {
                    continue;
                }
                sc.need_down.push(NeedWitness {
                    a: e.a,
                    b: e.b,
                    pin_thresh: thresh,
                });
            }
            sc.rem_down.push((sc.need_down.len() - d_start) as u32);
        }
        sc.need_up_off.push(sc.need_up.len());
        sc.need_down_off.push(sc.need_down.len());

        let mut total_rem = sc.need_up.len() + sc.need_down.len();
        if total_rem == 0 {
            return;
        }

        let (dl, dh) = (self.down.first[x as usize] as usize, self.down.first[x as usize + 1] as usize);
        let work: usize = if dh - dl < HEAVY_ARCS {
            0
        } else {
            (dl..dh)
                .map(|i| self.h.up_first[self.down.head[i] as usize + 1] as usize - self.down.arc[i] as usize - 1)
                .sum()
        };

        if work >= HEAVY_TRIANGLES {
            let nu = sc.need_up.len();
            let nd = sc.need_down.len();
            let needs = WitnessNeeds {
                up,
                up_off: &sc.need_up_off,
                up_items: &sc.need_up,
                down_off: &sc.need_down_off,
                down_items: &sc.need_down,
            };
            let (p_up, p_down) = (dl..dh)
                .into_par_iter()
                .with_min_len(16)
                .fold(
                    || (vec![WitnessPick::NONE; nu], vec![WitnessPick::NONE; nd], Vec::new(), Vec::new()),
                    |(mut b_up, mut b_down, mut t_z, mut turns), di| {
                        let mut bufs = WitnessScanBufs {
                            best_up: &mut b_up,
                            best_down: &mut b_down,
                            rem: None,
                            t_z: &mut t_z,
                            turns: &mut turns,
                        };
                        self.scan_witness_neighbor(&needs, self.down.head[di], self.down.arc[di], &mut bufs);
                        (b_up, b_down, t_z, turns)
                    },
                )
                .map(|(u, d, _, _)| (u, d))
                .reduce(
                    || (vec![WitnessPick::NONE; nu], vec![WitnessPick::NONE; nd]),
                    |(mut au, mut ad), (bu, bd)| {
                        for (a, b) in au.iter_mut().zip(bu) {
                            *a = a.prefer(b);
                        }
                        for (a, b) in ad.iter_mut().zip(bd) {
                            *a = a.prefer(b);
                        }
                        (au, ad)
                    },
                );
            for pick in p_up.into_iter().chain(p_down) {
                debug_assert!(pick.is_valid(), "surviving non-direct entry missing lower witness");
                if pick.is_valid() {
                    pins_down.push((self.basic_down_span[pick.arc_down as usize], pick.idx_down));
                    pins_up.push((self.basic_up_span[pick.arc_up as usize], pick.idx_up));
                }
            }
        } else {
            sc.best_up.clear();
            sc.best_up.resize(sc.need_up.len(), WitnessPick::NONE);
            sc.best_down.clear();
            sc.best_down.resize(sc.need_down.len(), WitnessPick::NONE);
            let needs = WitnessNeeds {
                up,
                up_off: &sc.need_up_off,
                up_items: &sc.need_up,
                down_off: &sc.need_down_off,
                down_items: &sc.need_down,
            };
            let mut bufs = WitnessScanBufs {
                best_up: &mut sc.best_up,
                best_down: &mut sc.best_down,
                rem: Some((&mut sc.rem_up, &mut sc.rem_down, &mut total_rem)),
                t_z: &mut sc.tmp_t,
                turns: &mut sc.turns,
            };
            for di in (dl..dh).rev() {
                if bufs.rem.as_ref().is_some_and(|r| *r.2 == 0) {
                    break;
                }
                self.scan_witness_neighbor(&needs, self.down.head[di], self.down.arc[di], &mut bufs);
            }
            for &pick in sc.best_up.iter().chain(&sc.best_down) {
                debug_assert!(pick.is_valid(), "surviving non-direct entry missing lower witness");
                if pick.is_valid() {
                    pins_down.push((self.basic_down_span[pick.arc_down as usize], pick.idx_down));
                    pins_up.push((self.basic_up_span[pick.arc_up as usize], pick.idx_up));
                }
            }
        }
    }

    /// Pins every lower excursion `(basic_down[zx], basic_up[zx])` used by the
    /// optimal loop path for each `LoopEntry` at `x`, preventing Phase 2 from
    /// deleting witnesses needed by `unpack_turn_loop`.
    fn pin_loop_witnesses(&self, x: u32, loops_x: &[LoopEntry], sc: &mut TopScratch, pins_up: &mut Vec<(u64, u16)>, pins_down: &mut Vec<(u64, u16)>) {
        let v_x = self.junction[x as usize];
        let arcs_x = self.g.out_arcs(v_x);
        let d_x = arcs_x.len();
        fill_raw_turns(self.g, self.m, self.dir_weights, v_x, &mut sc.t_x, &mut sc.turns);

        sc.loop_cost.clear();
        sc.loop_cost.resize(d_x * d_x, f64::INFINITY);
        sc.loop_wit.clear();
        sc.loop_wit.resize(d_x * d_x, LoopPinWit::None);

        for (qi, &de) in arcs_x.iter().enumerate() {
            if self.g.head(de) == v_x {
                let w = self.dir_weights[de as usize];
                if w.is_finite()
                    && let Some(pi) = arcs_x.iter().position(|&other| other == de ^ 1)
                {
                    let idx = qi * d_x + pi;
                    if f64::from(w) < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = f64::from(w);
                        sc.loop_wit[idx] = LoopPinWit::SelfLoop;
                    }
                }
            }
        }

        let (dl, dh) = (self.down.first[x as usize] as usize, self.down.first[x as usize + 1] as usize);
        for di in dl..dh {
            let z = self.down.head[di];
            let zx = self.down.arc[di];
            let w_xz = self.basic_down_arena.get(self.basic_down_span[zx as usize]);
            let w_zx = self.basic_up_arena.get(self.basic_up_span[zx as usize]);
            if w_xz.is_empty() || w_zx.is_empty() {
                continue;
            }
            let v_z = self.junction[z as usize];
            let d_z = self.g.out_arcs(v_z).len();
            fill_closed_turns(
                self.g,
                self.m,
                self.dir_weights,
                self.loop_arena.get(self.loop_span[z as usize]),
                v_z,
                &mut sc.tmp_t,
                &mut sc.turns,
            );
            for (i1, &e1) in w_xz.iter().enumerate() {
                let row_t = &sc.tmp_t[e1.b as usize * d_z..(e1.b as usize + 1) * d_z];
                let w1 = f64::from(e1.w);
                let base = e1.a as usize * d_x;
                for (i2, &e2) in w_zx.iter().enumerate() {
                    let t = row_t[e2.a as usize];
                    if !t.is_finite() {
                        continue;
                    }
                    let cand = w1 + t + f64::from(e2.w);
                    let idx = base + e2.b as usize;
                    if cand < sc.loop_cost[idx] {
                        sc.loop_cost[idx] = cand;
                        sc.loop_wit[idx] = LoopPinWit::Excursion {
                            zx,
                            idx_down: i1 as u16,
                            idx_up: i2 as u16,
                        };
                    }
                }
            }
        }

        let nv = 2 * d_x;
        let mut i = 0;
        while i < loops_x.len() {
            let p = loops_x[i].p as usize;
            let mut j = i + 1;
            while j < loops_x.len() && loops_x[j].p as usize == p {
                j += 1;
            }

            sc.loop_dist.clear();
            sc.loop_dist.resize(nv, (f64::INFINITY, u32::MAX));
            sc.loop_prev.clear();
            sc.loop_prev.resize(nv, usize::MAX);
            sc.loop_visited.clear();
            sc.loop_visited.resize(nv, false);
            sc.loop_dist[p] = (0.0, 0);

            for _ in 0..nv {
                let mut best_u = usize::MAX;
                let mut best_d = (f64::INFINITY, u32::MAX);
                for u in 0..nv {
                    if !sc.loop_visited[u] && (sc.loop_dist[u].0 < best_d.0 || (sc.loop_dist[u].0 == best_d.0 && sc.loop_dist[u].1 < best_d.1)) {
                        best_d = sc.loop_dist[u];
                        best_u = u;
                    }
                }
                if best_u == usize::MAX || !best_d.0.is_finite() {
                    break;
                }
                sc.loop_visited[best_u] = true;
                if best_u < d_x {
                    let row = &sc.t_x[best_u * d_x..(best_u + 1) * d_x];
                    for (qi, &t) in row.iter().enumerate() {
                        if !t.is_finite() {
                            continue;
                        }
                        let cand = (best_d.0 + t, best_d.1 + 1);
                        let dst_v = d_x + qi;
                        if cand.0 < sc.loop_dist[dst_v].0 || (cand.0 == sc.loop_dist[dst_v].0 && cand.1 < sc.loop_dist[dst_v].1) {
                            sc.loop_dist[dst_v] = cand;
                            sc.loop_prev[dst_v] = best_u;
                        }
                    }
                } else {
                    let qi = best_u - d_x;
                    let row = &sc.loop_cost[qi * d_x..(qi + 1) * d_x];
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

            for le in &loops_x[i..j] {
                let mut cur = d_x + le.q as usize;
                let mut hops = 0usize;
                while cur != p && cur != usize::MAX && hops <= nv {
                    let prev = sc.loop_prev[cur];
                    if prev == usize::MAX {
                        break;
                    }
                    if prev >= d_x && cur < d_x {
                        let qi = prev - d_x;
                        let pi = cur;
                        if let LoopPinWit::Excursion { zx, idx_down, idx_up } = sc.loop_wit[qi * d_x + pi] {
                            pins_down.push((self.basic_down_span[zx as usize], idx_down));
                            pins_up.push((self.basic_up_span[zx as usize], idx_up));
                        }
                    }
                    cur = prev;
                    hops += 1;
                }
            }
            i = j;
        }
    }
}

impl TopDownCtx<'_, '_> {
    fn customize_node_top_down(&self, x: u32, sc: &mut TopScratch) -> NodeTopOut {
        let base = &self.base;
        let up = base.h.up(x);
        let du = up.len();
        let has_lower = base.down.first[x as usize] < base.down.first[x as usize + 1];
        let loops_x = base.loop_arena.get(base.loop_span[x as usize]);
        let mut pins_up = Vec::new();
        let mut pins_down = Vec::new();

        if du < 2 {
            if has_lower {
                base.pin_shortcut_witnesses(x, None, sc, &mut pins_up, &mut pins_down);
                if !loops_x.is_empty() {
                    base.pin_loop_witnesses(x, loops_x, sc, &mut pins_up, &mut pins_down);
                }
            }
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
                pins_up,
                pins_down,
            };
        }

        let lo = base.h.up_first[x as usize] as usize;
        let v_x = base.junction[x as usize];
        let d_x = base.g.out_arcs(v_x).len();

        sc.arc_off.clear();
        sc.t_ups_off.clear();
        sc.t_ups.clear();
        sc.x_to_u_off.clear();
        sc.x_to_u_out.clear();
        sc.u_in_to_x_off.clear();
        sc.u_in_to_x.clear();

        let mut total_cells = 0usize;
        for (i, &u) in up.iter().enumerate() {
            let v_u = base.junction[u as usize];
            let d_u = base.g.out_arcs(v_u).len();
            sc.arc_off.push(total_cells);
            total_cells += d_x * d_u;

            sc.t_ups_off.push(sc.t_ups.len());
            fill_closed_turns(
                base.g,
                base.m,
                base.dir_weights,
                base.loop_arena.get(base.loop_span[u as usize]),
                v_u,
                &mut sc.tmp_t,
                &mut sc.turns,
            );
            sc.t_ups.extend_from_slice(&sc.tmp_t);

            let w_xu = base.basic_up_arena.get(base.basic_up_span[lo + i]);
            let w_ux = base.basic_down_arena.get(base.basic_down_span[lo + i]);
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
            let d_u = base.g.out_arcs(base.junction[u as usize]).len();
            let off = sc.arc_off[i];
            for &e in base.basic_up_arena.get(base.basic_up_span[lo + i]) {
                sc.perf_up[off + e.a as usize * d_u + e.b as usize] = f64::from(e.w);
            }
            for &e in base.basic_down_arena.get(base.basic_down_span[lo + i]) {
                sc.perf_down[off + e.a as usize * d_x + e.b as usize] = f64::from(e.w);
            }
        }

        if du * (du - 1) / 2 >= HEAVY_TRIANGLES {
            let comp = UpperComposed {
                arc_off: &sc.arc_off,
                x_to_u_off: &sc.x_to_u_off,
                x_to_u_out: &sc.x_to_u_out,
                u_in_to_x_off: &sc.u_in_to_x_off,
                u_in_to_x: &sc.u_in_to_x,
            };
            let (p_up, p_down) = (0..du - 1)
                .into_par_iter()
                .with_min_len(16)
                .fold(
                    || (vec![f64::INFINITY; total_cells], vec![f64::INFINITY; total_cells]),
                    |(mut o_up, mut o_down), i| {
                        self.pull_upper_pair(up, d_x, &comp, i, &mut o_up, &mut o_down);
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
            let comp = UpperComposed {
                arc_off: &sc.arc_off,
                x_to_u_off: &sc.x_to_u_off,
                x_to_u_out: &sc.x_to_u_out,
                u_in_to_x_off: &sc.u_in_to_x_off,
                u_in_to_x: &sc.u_in_to_x,
            };
            for i in 0..du - 1 {
                self.pull_upper_pair(up, d_x, &comp, i, &mut sc.perf_up, &mut sc.perf_down);
            }
        }

        fill_closed_turns(base.g, base.m, base.dir_weights, loops_x, v_x, &mut sc.t_x, &mut sc.turns);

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
            let d_u = base.g.out_arcs(base.junction[u as usize]).len();
            let off = sc.arc_off[i];
            let t_u = &sc.t_ups[sc.t_ups_off[i]..sc.t_ups_off[i + 1]];
            let pu_mat = &sc.perf_up[off..off + d_x * d_u];
            let pd_mat = &sc.perf_down[off..off + d_u * d_x];

            prune_local(pu_mat, d_x, d_u, &sc.t_x, Some(t_u), &mut sc.prune_sc, &mut perf_up_entries);
            prune_local(pd_mat, d_u, d_x, t_u, Some(&sc.t_x), &mut sc.prune_sc, &mut perf_down_entries);

            let bu_span = base.basic_up_span[lo + i];
            let bd_span = base.basic_down_span[lo + i];
            let bu = base.basic_up_arena.get(bu_span);
            let bd = base.basic_down_arena.get(bd_span);
            let pu = PerfectMat {
                mat: pu_mat,
                d_u: d_x,
                d_v: d_u,
                t_u: &sc.t_x,
                t_v: t_u,
            };
            let pd = PerfectMat {
                mat: pd_mat,
                d_u,
                d_v: d_x,
                t_u,
                t_v: &sc.t_x,
            };
            let (de_u, dd_u) = filter_basic_against_perfect(bu, bu_span, self.pin_up, &pu, &mut sc.a_pb, &mut sc.m_perf, &mut kept_up_entries);
            let (de_d, dd_d) = filter_basic_against_perfect(bd, bd_span, self.pin_down, &pd, &mut sc.a_pb, &mut sc.m_perf, &mut kept_down_entries);
            pruned_entries += de_u + de_d;
            pruned_dirs += dd_u + dd_d;

            perf_up_off.push(perf_up_entries.len() as u32);
            perf_down_off.push(perf_down_entries.len() as u32);
            kept_up_off.push(kept_up_entries.len() as u32);
            kept_down_off.push(kept_down_entries.len() as u32);
        }

        if has_lower {
            let kept = KeptArcEntries {
                up_off: &kept_up_off,
                up_entries: &kept_up_entries,
                down_off: &kept_down_off,
                down_entries: &kept_down_entries,
            };
            base.pin_shortcut_witnesses(x, Some(kept), sc, &mut pins_up, &mut pins_down);
            if !loops_x.is_empty() {
                base.pin_loop_witnesses(x, loops_x, sc, &mut pins_up, &mut pins_down);
            }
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
            pins_up,
            pins_down,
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
}
