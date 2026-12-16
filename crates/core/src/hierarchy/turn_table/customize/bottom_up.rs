//! Phase 1 of turn-table CCH customization: bottom-up level-parallel
//! triangle pulling, lower-loop turn closure `T^*_x`, and local dominance pruning.

use super::super::{Entry, LoopEntry};
use super::{
    BottomState, Composed, CustomizeCtx, LEVEL_BATCH, PagedArena, PhaseInput, PruneScratch, compose_with_turn, fill_closed_turns, fill_raw_turns, prune_local,
    relax_composed_then_entries, relax_entries_then_composed,
};
use crate::hierarchy::customize::{HEAVY_ARCS, HEAVY_TRIANGLES};
use rayon::prelude::*;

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

struct NodeBottomOut {
    x: u32,
    loops: Vec<LoopEntry>,
    up_off: Vec<u32>,
    up_entries: Vec<Entry>,
    down_off: Vec<u32>,
    down_entries: Vec<Entry>,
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

pub(super) fn run_bottom_up(input: &PhaseInput<'_, '_>, stop: &(dyn Fn() -> bool + Sync)) -> Option<BottomState> {
    let n = input.h.n_states();
    let num_arcs = input.h.n_arcs();
    let junction = &input.prep.junction;
    let first = &input.prep.level_first;
    let items = &input.prep.level_items;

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
                    g: input.g,
                    m: input.m,
                    dir_weights: input.dir_weights,
                    h: input.h,
                    down: input.down,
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
                let lo = input.h.up_first[x as usize] as usize;
                let du = input.h.up_first[x as usize + 1] as usize - lo;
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

    Some(BottomState {
        basic_up_arena,
        basic_down_arena,
        basic_up_span,
        basic_down_span,
        loop_arena,
        loop_span,
    })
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
            relax_composed_then_entries(bufs.x_to_z_out, w_zx, d_x, bufs.loop_ex);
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
                    relax_composed_then_entries(bufs.x_to_z_out, w_zy, d_y, &mut bufs.own_up[off..off + d_x * d_y]);
                }
            }
            if !bufs.z_in_to_x.is_empty() {
                let w_yz = self.basic_down_arena.get(self.basic_down_span[zy]);
                if !w_yz.is_empty() {
                    relax_entries_then_composed(w_yz, bufs.z_in_to_x, d_x, &mut bufs.own_down[off..off + d_y * d_x]);
                }
            }
        }
    }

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
