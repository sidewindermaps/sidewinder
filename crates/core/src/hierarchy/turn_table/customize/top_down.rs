//! Phase 2 of turn-table CCH customization: top-down perfect customization,
//! witness pinning (`PinBits`), and dominated-entry pruning.

use super::super::{Entry, LoopEntry};
use super::{
    BottomState, Composed, CustomizeCtx, LEVEL_BATCH, PERFECT_EPS_REL, PagedArena, PhaseInput, PinBits, PruneScratch, SPAN_ALT_ARENA, compose_with_turn,
    fill_closed_turns, fill_raw_turns, get_span, pin_thresh, prune_local, relax_composed_then_entries, relax_entries_then_composed,
};
use crate::hierarchy::customize::{HEAVY_ARCS, HEAVY_TRIANGLES};
use rayon::prelude::*;

pub(super) struct TopDownState {
    pub(super) final_up_arena: PagedArena<Entry>,
    pub(super) final_down_arena: PagedArena<Entry>,
    pub(super) pruned_entries: u64,
    pub(super) pruned_dirs: u64,
}

impl TopDownState {
    pub(super) fn empty() -> Self {
        Self {
            final_up_arena: PagedArena::new(),
            final_down_arena: PagedArena::new(),
            pruned_entries: 0,
            pruned_dirs: 0,
        }
    }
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

pub(super) fn run_top_down(input: &PhaseInput<'_, '_>, bottom: &mut BottomState, stop: &(dyn Fn() -> bool + Sync)) -> Option<TopDownState> {
    let num_arcs = input.h.n_arcs();
    let junction = &input.prep.junction;
    let first = &input.prep.level_first;
    let items = &input.prep.level_items;

    let mut pruned_entries = 0u64;
    let mut pruned_dirs = 0u64;
    let mut final_up_arena = PagedArena::<Entry>::new();
    let mut final_down_arena = PagedArena::<Entry>::new();

    let mut perf_up_arena = PagedArena::<Entry>::new();
    let mut perf_down_arena = PagedArena::<Entry>::new();
    let mut perf_up_span = vec![0u64; num_arcs];
    let mut perf_down_span = vec![0u64; num_arcs];
    let mut pin_up = PinBits::for_arena(&bottom.basic_up_arena);
    let mut pin_down = PinBits::for_arena(&bottom.basic_down_arena);

    for l in (0..first.len() - 1).rev() {
        if stop() {
            return None;
        }
        let level = &items[first[l] as usize..first[l + 1] as usize];
        for batch in level.chunks(LEVEL_BATCH) {
            let level_out: Vec<NodeTopOut> = {
                let ctx = TopDownCtx {
                    base: CustomizeCtx {
                        g: input.g,
                        m: input.m,
                        dir_weights: input.dir_weights,
                        h: input.h,
                        down: input.down,
                        junction,
                        basic_up_arena: &bottom.basic_up_arena,
                        basic_down_arena: &bottom.basic_down_arena,
                        basic_up_span: &bottom.basic_up_span,
                        basic_down_span: &bottom.basic_down_span,
                        loop_arena: &bottom.loop_arena,
                        loop_span: &bottom.loop_span,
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
                let lo = input.h.up_first[x as usize] as usize;
                let du = input.h.up_first[x as usize + 1] as usize - lo;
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
                        perf_up_span[lo + i] = bottom.basic_up_span[lo + i] | SPAN_ALT_ARENA;
                        perf_down_span[lo + i] = bottom.basic_down_span[lo + i] | SPAN_ALT_ARENA;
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
                        let orig_u_len = (bottom.basic_up_span[lo + i] & 0xFFFF) as usize;
                        if ku.is_empty() {
                            bottom.basic_up_span[lo + i] = 0;
                        } else if ku.len() < orig_u_len {
                            bottom.basic_up_span[lo + i] = final_up_arena.push_slice(ku) | SPAN_ALT_ARENA;
                        }

                        let kd_lo = out.kept_down_off[i] as usize;
                        let kd_hi = out.kept_down_off[i + 1] as usize;
                        let kd = &out.kept_down_entries[kd_lo..kd_hi];
                        let orig_d_len = (bottom.basic_down_span[lo + i] & 0xFFFF) as usize;
                        if kd.is_empty() {
                            bottom.basic_down_span[lo + i] = 0;
                        } else if kd.len() < orig_d_len {
                            bottom.basic_down_span[lo + i] = final_down_arena.push_slice(kd) | SPAN_ALT_ARENA;
                        }
                    }
                }
            }
        }
    }

    Some(TopDownState {
        final_up_arena,
        final_down_arena,
        pruned_entries,
        pruned_dirs,
    })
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
                relax_composed_then_entries(xu_out, w_uv, d_v, &mut perf_up[off_j..off_j + d_x * d_v]);
            }
            // 2. v -> u -> x into perf_down[j]
            if !w_vu.is_empty() && !ux_in.is_empty() {
                relax_entries_then_composed(w_vu, ux_in, d_x, &mut perf_down[off_j..off_j + d_v * d_x]);
            }
            // 3. x -> v -> u into perf_up[i]
            if !xv_out.is_empty() && !w_vu.is_empty() {
                relax_composed_then_entries(xv_out, w_vu, d_u, &mut perf_up[off_i..off_i + d_x * d_u]);
            }
            // 4. u -> v -> x into perf_down[i]
            if !w_uv.is_empty() && !vx_in.is_empty() {
                relax_entries_then_composed(w_uv, vx_in, d_x, &mut perf_down[off_i..off_i + d_u * d_x]);
            }
        }
    }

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

struct WitnessDirPair<'a> {
    arc_down: u32,
    w_down: &'a [Entry],
    arc_up: u32,
    w_up: &'a [Entry],
}

struct RemCounters<'a> {
    per_arc: &'a mut u32,
    total: &'a mut usize,
}

#[inline]
fn scan_witness_dir(
    z: u32,
    d_z: usize,
    t_z: &[f64],
    pair: WitnessDirPair<'_>,
    needs: &[NeedWitness],
    best: &mut [WitnessPick],
    mut rem: Option<RemCounters<'_>>,
) {
    for (ni, &need) in needs.iter().enumerate() {
        if best[ni].hit && best[ni].z >= z {
            continue;
        }
        'pair: for (i1, &e1) in pair.w_down.iter().enumerate() {
            if e1.a != need.a {
                continue;
            }
            let w1 = f64::from(e1.w);
            if w1 > need.pin_thresh && w1 >= best[ni].cand {
                continue;
            }
            let row_t = &t_z[e1.b as usize * d_z..(e1.b as usize + 1) * d_z];
            for (i2, &e2) in pair.w_up.iter().enumerate() {
                if e2.b != need.b {
                    continue;
                }
                let sum_w = w1 + f64::from(e2.w);
                if sum_w > need.pin_thresh && sum_w >= best[ni].cand {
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
                    arc_down: pair.arc_down,
                    idx_down: i1 as u16,
                    arc_up: pair.arc_up,
                    idx_up: i2 as u16,
                };
                let was_hit = best[ni].hit;
                best[ni] = best[ni].prefer(pick);
                if hit {
                    if !was_hit && let Some(r) = rem.as_mut() {
                        *r.per_arc -= 1;
                        *r.total -= 1;
                    }
                    break 'pair;
                }
            }
        }
    }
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
                let rem = bufs.rem.as_mut().map(|r| RemCounters {
                    per_arc: &mut r.0[k],
                    total: &mut *r.2,
                });
                scan_witness_dir(
                    z,
                    d_z,
                    bufs.t_z,
                    WitnessDirPair {
                        arc_down: zx,
                        w_down: w_xz,
                        arc_up: zy as u32,
                        w_up: w_zy,
                    },
                    &needs.up_items[u_lo..u_hi],
                    &mut bufs.best_up[u_lo..u_hi],
                    rem,
                );
            }
            if !w_yz.is_empty() {
                let rem = bufs.rem.as_mut().map(|r| RemCounters {
                    per_arc: &mut r.1[k],
                    total: &mut *r.2,
                });
                scan_witness_dir(
                    z,
                    d_z,
                    bufs.t_z,
                    WitnessDirPair {
                        arc_down: zy as u32,
                        w_down: w_yz,
                        arc_up: zx,
                        w_up: w_zx,
                    },
                    &needs.down_items[d_lo..d_hi],
                    &mut bufs.best_down[d_lo..d_hi],
                    rem,
                );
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
