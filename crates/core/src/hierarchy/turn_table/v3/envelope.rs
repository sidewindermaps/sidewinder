//! 1D piecewise-linear concave lower-envelope arithmetic (plain, witnessed, and
//! tagged) plus rung-pinned relative-error thinning and concave dominance filters.

use super::super::customize::front::WIT_DIRECT;

/// Numerical tolerance for exact lower-hull construction (deduplicates f64
/// re-association noise `~1e-15` while staying 1000x tighter than f32 ULP).
pub(crate) const EPS_NUM_REL: f64 = 1e-10;

/// Normalize `-0.0` to `+0.0` for deterministic f32 serialization.
#[inline(always)]
pub(crate) fn norm_f32(v: f64) -> f32 {
    let x = v as f32;
    if x == 0.0 { 0.0 } else { x }
}

/// One f64 affine cost segment `C(d) = w0 + l * d` (`l` in km).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Seg {
    pub(crate) w0: f64,
    pub(crate) l: f64,
}

impl Seg {
    #[inline(always)]
    pub(crate) fn eval(self, d: f64) -> f64 {
        self.w0 + self.l * d
    }

    #[inline(always)]
    pub(crate) fn add(self, other: Seg) -> Seg {
        Seg {
            w0: self.w0 + other.w0,
            l: self.l + other.l,
        }
    }
}

/// One f64 affine segment with its exact bottom-up witness rank (`WIT_DIRECT` or `< x`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WitSeg {
    pub(crate) w0: f64,
    pub(crate) l: f64,
    pub(crate) z: u32,
}

impl WitSeg {
    #[inline(always)]
    pub(crate) fn seg(self) -> Seg {
        Seg { w0: self.w0, l: self.l }
    }

    #[inline(always)]
    pub(crate) fn eval(self, d: f64) -> f64 {
        self.w0 + self.l * d
    }

    #[inline(always)]
    pub(crate) fn from_seg(s: Seg, z: u32) -> Self {
        Self { w0: s.w0, l: s.l, z }
    }
}

/// Compact f32 witnessed segment `(w0, l, z)` (12 bytes) for Phase-1 spill & TD encoding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WitSegF32 {
    pub(crate) w0: f32,
    pub(crate) l: f32,
    pub(crate) z: u32,
}

impl WitSegF32 {
    #[inline(always)]
    pub(crate) fn seg(self) -> Seg {
        Seg {
            w0: f64::from(self.w0),
            l: f64::from(self.l),
        }
    }

    #[inline(always)]
    pub(crate) fn to_wit_f64(self) -> WitSeg {
        WitSeg {
            w0: f64::from(self.w0),
            l: f64::from(self.l),
            z: self.z,
        }
    }

    #[inline(always)]
    pub(crate) fn eval(self, d: f64) -> f64 {
        f64::from(self.w0) + f64::from(self.l) * d
    }
}

/// Intersection `d` of two lines `a` and `b` with `a.l > b.l`.
#[inline(always)]
pub(crate) fn seg_intersect(a: Seg, b: Seg) -> f64 {
    debug_assert!(a.l > b.l);
    (b.w0 - a.w0) / (a.l - b.l)
}

/// Piecewise-linear concave lower envelope on `[d_min, d_max]`.
/// Stores up to 2 segments inline to avoid heap allocations for ~90%+ of cells.
#[derive(Clone, Debug, Default)]
pub(crate) enum Env {
    #[default]
    Inf,
    One(Seg),
    Two([Seg; 2]),
    Many(Vec<Seg>),
}

impl Env {
    #[inline(always)]
    pub(crate) fn is_inf(&self) -> bool {
        matches!(self, Env::Inf)
    }

    #[inline(always)]
    pub(crate) fn is_finite(&self) -> bool {
        !self.is_inf()
    }

    #[inline(always)]
    pub(crate) fn as_slice(&self) -> &[Seg] {
        match self {
            Env::Inf => &[],
            Env::One(s) => std::slice::from_ref(s),
            Env::Two(pair) => pair.as_slice(),
            Env::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn from_slice(s: &[Seg]) -> Self {
        match s.len() {
            0 => Env::Inf,
            1 => Env::One(s[0]),
            2 => Env::Two([s[0], s[1]]),
            _ => Env::Many(s.to_vec()),
        }
    }
}

/// Witnessed piecewise-linear concave lower envelope for Phase-1 BU frontal matrices.
#[derive(Clone, Debug, Default)]
pub(crate) enum WitEnv {
    #[default]
    Inf,
    One(WitSeg),
    Many(Vec<WitSeg>),
}

impl WitEnv {
    #[inline(always)]
    pub(crate) fn is_inf(&self) -> bool {
        matches!(self, WitEnv::Inf)
    }

    #[inline(always)]
    pub(crate) fn is_finite(&self) -> bool {
        !self.is_inf()
    }

    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        match self {
            WitEnv::Inf => 0,
            WitEnv::One(_) => 1,
            WitEnv::Many(v) => v.len(),
        }
    }

    #[inline(always)]
    pub(crate) fn as_slice(&self) -> &[WitSeg] {
        match self {
            WitEnv::Inf => &[],
            WitEnv::One(s) => std::slice::from_ref(s),
            WitEnv::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn from_slice(s: &[WitSeg]) -> Self {
        match s.len() {
            0 => WitEnv::Inf,
            1 => WitEnv::One(s[0]),
            _ => WitEnv::Many(s.to_vec()),
        }
    }
}

/// Reusable scratch buffers for zero-allocation `env_thin_rel_pinned_indices`.
#[derive(Default)]
pub(crate) struct ThinScratch {
    bp: Vec<f64>,
    intervals: Vec<(f64, f64)>,
    keep: Vec<bool>,
    pub(crate) chosen: Vec<usize>,
    seg_tmp: Vec<Seg>,
}

/// Online thinning guard parameters applied inside large fronts or high-segment cells.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OnlineGuard<'a> {
    pub(crate) eps: f64,
    pub(crate) large_front: bool,
    pub(crate) min_segs: usize,
    pub(crate) pin_rungs: &'a [f64],
}

impl<'a> OnlineGuard<'a> {
    #[inline(always)]
    pub(crate) const fn disabled() -> Self {
        Self {
            eps: 0.0,
            large_front: false,
            min_segs: usize::MAX,
            pin_rungs: &[],
        }
    }

    /// Fast inner-loop safety cap (avoids inner-loop thinning churn on small
    /// merges while capping extreme single-cell runaway inside large fronts).
    #[inline(always)]
    pub(crate) fn should_thin(&self, len: usize) -> bool {
        self.eps > 0.0 && self.large_front && len > self.min_segs.max(12)
    }

    /// Deferred post-pivot / post-tile cleanup on modified cells only:
    /// collapses `Env::Many` slivers above `min_segs` (default `2`) back to
    /// inline `Env::Two` before future pivots or Phase-1 spill read the cell.
    #[inline(always)]
    pub(crate) fn should_thin_deferred(&self, len: usize) -> bool {
        self.eps > 0.0 && self.large_front && len > self.min_segs.max(2)
    }
}

/// Computes 3-point `[lo_lb, gm_lb, hi_lb]` f32 lower bounds on `(env(d_min), env(d_gm), env(d_max))`
/// for zero-pointer-chase dominance rejection.
#[inline(always)]
pub(crate) fn env_bounds_lb(env: &Env, d_min: f64, d_gm: f64, d_max: f64) -> [f32; 3] {
    const LB: f64 = 1.0 - 1e-6;
    match env {
        Env::Inf => [f32::INFINITY; 3],
        Env::One(s) => [(s.eval(d_min) * LB) as f32, (s.eval(d_gm) * LB) as f32, (s.eval(d_max) * LB) as f32],
        Env::Two([a, b]) => [
            (a.eval(d_min) * LB) as f32,
            (a.eval(d_gm).min(b.eval(d_gm)) * LB) as f32,
            (b.eval(d_max) * LB) as f32,
        ],
        Env::Many(v) => [
            (v[0].eval(d_min) * LB) as f32,
            (eval_slice(v, d_gm) * LB) as f32,
            (v[v.len() - 1].eval(d_max) * LB) as f32,
        ],
    }
}

/// Computes 3-point `[sL_lo, max(sL_gm, sR_gm), sR_hi]` f32 upper bounds for two tangent lines
/// `sL = argmin env(d_q1)` (on `[d_min, d_gm]`) and `sR = argmin env(d_q3)` (on `[d_gm, d_max]`).
#[inline(always)]
pub(crate) fn env_dom_ub(env: &Env, d_min: f64, d_q1: f64, d_gm: f64, d_q3: f64, d_max: f64) -> [f32; 3] {
    const UB: f64 = 1.0 + 1e-5;
    match env {
        Env::Inf => [f32::INFINITY; 3],
        Env::One(s) => [(s.eval(d_min) * UB) as f32, (s.eval(d_gm) * UB) as f32, (s.eval(d_max) * UB) as f32],
        Env::Two([s0, s1]) => {
            let sl = if s0.eval(d_q1) <= s1.eval(d_q1) { *s0 } else { *s1 };
            let sr = if s0.eval(d_q3) <= s1.eval(d_q3) { *s0 } else { *s1 };
            [
                (sl.eval(d_min) * UB) as f32,
                (sl.eval(d_gm).max(sr.eval(d_gm)) * UB) as f32,
                (sr.eval(d_max) * UB) as f32,
            ]
        }
        Env::Many(v) => {
            let mut sl = v[0];
            let mut sl_v = sl.eval(d_q1);
            let mut sr = v[0];
            let mut sr_v = sr.eval(d_q3);
            for &s in &v[1..] {
                let v1 = s.eval(d_q1);
                if v1 < sl_v {
                    sl_v = v1;
                    sl = s;
                }
                let v3 = s.eval(d_q3);
                if v3 < sr_v {
                    sr_v = v3;
                    sr = s;
                }
            }
            [
                (sl.eval(d_min) * UB) as f32,
                (sl.eval(d_gm).max(sr.eval(d_gm)) * UB) as f32,
                (sr.eval(d_max) * UB) as f32,
            ]
        }
    }
}

/// Exact O(k) sufficient test proving a concave candidate `C` with values `(c_a, c_b)` on `[a, b]`
/// satisfies `C(d) >= min_{s in v} s(d)` everywhere on `[a, b]`.
#[inline(always)]
fn is_dominated_on_interval(c_a: f64, c_b: f64, v: &[Seg], a: f64, b: f64, inv_ab: f64) -> bool {
    let mut min_a = f64::INFINITY;
    let mut min_b = f64::INFINITY;
    for &s in v {
        let sa = s.eval(a);
        let sb = s.eval(b);
        if c_a >= sa && c_b >= sb {
            return true;
        }
        if sa < min_a {
            min_a = sa;
        }
        if sb < min_b {
            min_b = sb;
        }
    }
    if c_a < min_a || c_b < min_b {
        return false;
    }
    let slope_l = (c_b - c_a) * inv_ab;
    if slope_l >= v[0].l || slope_l <= v[v.len() - 1].l {
        return true;
    }
    for i in 1..v.len() {
        if v[i].l <= slope_l {
            let bp = seg_intersect(v[i - 1], v[i]);
            if bp <= a || bp >= b {
                return true;
            }
            let l_bp = c_a + slope_l * (bp - a);
            let d_bp = v[i].eval(bp);
            return l_bp >= d_bp + 1e-12 * d_bp.max(1.0);
        }
    }
    false
}

/// Exact 3-point sufficient test guaranteeing a concave candidate `C` with values
/// `(cand_lo, cand_gm, cand_hi)` at `(d_min, d_gm, d_max)` satisfies `C(d) >= dst(d)` everywhere.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn is_dominated_by_env_3pt(
    cand_lo: f64,
    cand_gm: f64,
    cand_hi: f64,
    dst: &Env,
    d_min: f64,
    d_gm: f64,
    d_max: f64,
    inv_lo: f64,
    inv_hi: f64,
) -> bool {
    match dst {
        Env::Inf => false,
        Env::One(s) => cand_lo >= s.eval(d_min) && cand_hi >= s.eval(d_max),
        Env::Two(pair) => {
            is_dominated_on_interval(cand_lo, cand_gm, pair, d_min, d_gm, inv_lo) && is_dominated_on_interval(cand_gm, cand_hi, pair, d_gm, d_max, inv_hi)
        }
        Env::Many(v) => {
            is_dominated_on_interval(cand_lo, cand_gm, v, d_min, d_gm, inv_lo) && is_dominated_on_interval(cand_gm, cand_hi, v, d_gm, d_max, inv_hi)
        }
    }
}

/// Witnessed twin of `is_dominated_by_env` for Phase-1 BU Schur complement.
#[inline(always)]
pub(crate) fn is_dominated_by_wit_env(cand_lo: f64, cand_hi: f64, dst: &WitEnv, d_min: f64, d_max: f64, inv_span: f64) -> bool {
    match dst {
        WitEnv::Inf => false,
        WitEnv::One(s) => cand_lo >= s.eval(d_min) && cand_hi >= s.eval(d_max),
        WitEnv::Many(v) => {
            let last = v.len() - 1;
            let d_hi = v[last].eval(d_max);
            if cand_lo >= d_hi {
                return true;
            }
            let d_lo = v[0].eval(d_min);
            if cand_lo < d_lo || cand_hi < d_hi {
                return false;
            }
            for &s in v.iter() {
                if cand_lo >= s.eval(d_min) && cand_hi >= s.eval(d_max) {
                    return true;
                }
            }
            let slope_l = (cand_hi - cand_lo) * inv_span;
            if slope_l >= v[0].l || slope_l <= v[last].l {
                return true;
            }
            for i in 1..v.len() {
                if v[i].l <= slope_l {
                    let bp = seg_intersect(v[i - 1].seg(), v[i].seg());
                    let l_bp = cand_lo + slope_l * (bp - d_min);
                    let d_bp = v[i].eval(bp);
                    return l_bp >= d_bp + 1e-12 * d_bp.max(1.0);
                }
            }
            false
        }
    }
}

/// Runs deferred `OnlineGuard` thinning once on a cell after a row/tile finishes.
#[inline]
pub(crate) fn thin_env_deferred(dst: &mut Env, d_min: f64, d_max: f64, guard: OnlineGuard<'_>, thin_sc: &mut ThinScratch) {
    if let Env::Many(v) = dst
        && guard.should_thin_deferred(v.len())
    {
        env_thin_rel_pinned_indices(v, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
        if thin_sc.chosen.len() < v.len() {
            match thin_sc.chosen.len() {
                1 => *dst = Env::One(v[thin_sc.chosen[0]]),
                2 => *dst = Env::Two([v[thin_sc.chosen[0]], v[thin_sc.chosen[1]]]),
                _ => {
                    for (di, &si) in thin_sc.chosen.iter().enumerate() {
                        v[di] = v[si];
                    }
                    v.truncate(thin_sc.chosen.len());
                }
            }
        }
    }
}

/// Runs deferred `OnlineGuard` thinning once on a witnessed cell after a row finishes.
#[inline]
pub(crate) fn thin_wit_env_deferred(dst: &mut WitEnv, d_min: f64, d_max: f64, guard: OnlineGuard<'_>, thin_sc: &mut ThinScratch) {
    if let WitEnv::Many(v) = dst
        && guard.should_thin_deferred(v.len())
    {
        thin_sc.seg_tmp.clear();
        thin_sc.seg_tmp.reserve(v.len());
        for s in v.iter() {
            thin_sc.seg_tmp.push(s.seg());
        }
        let segs = std::mem::take(&mut thin_sc.seg_tmp);
        env_thin_rel_pinned_indices(&segs, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
        thin_sc.seg_tmp = segs;
        if thin_sc.chosen.len() < v.len() {
            if thin_sc.chosen.len() == 1 {
                *dst = WitEnv::One(v[thin_sc.chosen[0]]);
            } else {
                for (di, &si) in thin_sc.chosen.iter().enumerate() {
                    v[di] = v[si];
                }
                v.truncate(thin_sc.chosen.len());
            }
        }
    }
}

/// Evaluates a lower envelope slice at `d` (`min_i (w0_i + l_i * d)`).
#[inline]
pub(crate) fn eval_slice(segs: &[Seg], d: f64) -> f64 {
    if segs.is_empty() {
        return f64::INFINITY;
    }
    let mut best = segs[0].eval(d);
    for &s in &segs[1..] {
        let v = s.eval(d);
        if v < best {
            best = v;
        }
    }
    best
}

/// Evaluates a witnessed f32 slice at `d`, returning `(best_cost, winning_seg)`.
#[inline]
pub(crate) fn eval_wit_slice_f32(segs: &[WitSegF32], d: f64) -> (f64, WitSegF32) {
    debug_assert!(!segs.is_empty());
    let mut best_s = segs[0];
    let mut best = best_s.eval(d);
    for &s in &segs[1..] {
        let v = s.eval(d);
        if v < best {
            best = v;
            best_s = s;
        }
    }
    (best, best_s)
}

/// Pushes candidate segment `c` onto lower-hull `stack` (candidates must arrive
/// in non-increasing order of `l`). Division-free exact cross-product determinant.
#[inline]
pub(crate) fn push_hull(stack: &mut Vec<Seg>, c: Seg, d_min: f64, d_max: f64) {
    let c_lo = c.eval(d_min);
    let c_hi = c.eval(d_max);
    loop {
        let Some(&top) = stack.last() else {
            stack.push(c);
            return;
        };
        let top_lo = top.eval(d_min);
        let top_hi = top.eval(d_max);
        let tol_hi = EPS_NUM_REL * top_hi.min(c_hi).max(1.0);
        if c_hi >= top_hi - tol_hi {
            return;
        }
        let tol_lo = EPS_NUM_REL * top_lo.min(c_lo).max(1.0);
        if c_lo <= top_lo + tol_lo {
            stack.pop();
            continue;
        }
        debug_assert!(top.l > c.l);
        if stack.len() >= 2 {
            let prev = stack[stack.len() - 2];
            let dl_pt = prev.l - top.l;
            let dl_tc = top.l - c.l;
            let det = (c.w0 - top.w0) * dl_pt - (top.w0 - prev.w0) * dl_tc;
            if det <= 0.0 {
                stack.pop();
                continue;
            }
            let dl_pc = prev.l - c.l;
            let top_star_scaled = top.w0 * dl_pc + top.l * (c.w0 - prev.w0);
            if det <= EPS_NUM_REL * top_star_scaled.max(dl_pc) {
                stack.pop();
                continue;
            }
        }
        stack.push(c);
        return;
    }
}

/// Pushes candidate witnessed segment `c` onto lower-hull `stack` (non-increasing `l`).
/// On exact ties, `WIT_DIRECT` wins over shortcuts.
#[inline]
pub(crate) fn push_hull_wit(stack: &mut Vec<WitSeg>, c: WitSeg, d_min: f64, d_max: f64) {
    let c_lo = c.eval(d_min);
    let c_hi = c.eval(d_max);
    loop {
        let Some(&top) = stack.last() else {
            stack.push(c);
            return;
        };
        let top_lo = top.eval(d_min);
        let top_hi = top.eval(d_max);
        let tol_hi = EPS_NUM_REL * top_hi.min(c_hi).max(1.0);
        let tol_lo = EPS_NUM_REL * top_lo.min(c_lo).max(1.0);
        if c_hi >= top_hi - tol_hi {
            if c.z == WIT_DIRECT && top.z != WIT_DIRECT && c_lo <= top_lo + tol_lo && c_hi <= top_hi + tol_hi {
                *stack.last_mut().unwrap() = c;
            }
            return;
        }
        if c_lo <= top_lo + tol_lo {
            stack.pop();
            continue;
        }
        debug_assert!(top.l > c.l);
        if stack.len() >= 2 {
            let prev = stack[stack.len() - 2];
            let dl_pt = prev.l - top.l;
            let dl_tc = top.l - c.l;
            let det = (c.w0 - top.w0) * dl_pt - (top.w0 - prev.w0) * dl_tc;
            if det <= 0.0 {
                stack.pop();
                continue;
            }
            let dl_pc = prev.l - c.l;
            let top_star_scaled = top.w0 * dl_pc + top.l * (c.w0 - prev.w0);
            if det <= EPS_NUM_REL * top_star_scaled.max(dl_pc) {
                stack.pop();
                continue;
            }
        }
        stack.push(c);
        return;
    }
}

/// Builds the exact lower envelope on `[d_min, d_max]` from an unsorted slice of segments.
pub(crate) fn build_envelope(cands: &mut [Seg], d_min: f64, d_max: f64, out: &mut Vec<Seg>) {
    out.clear();
    if cands.is_empty() {
        return;
    }
    cands.sort_unstable_by(|a, b| b.l.total_cmp(&a.l).then_with(|| a.w0.total_cmp(&b.w0)));
    for &c in cands.iter() {
        push_hull(out, c, d_min, d_max);
    }
}

/// Quantizes a witnessed `f64` envelope to clean `f32` segments preserving strict slope order
/// and valid breakpoints on `[d_min, d_max]`.
#[inline]
pub(crate) fn quantize_wit_envelope_f32(segs: &[WitSeg], d_min: f64, d_max: f64, tmp: &mut Vec<WitSeg>, hull: &mut Vec<WitSeg>, out: &mut Vec<WitSegF32>) {
    if segs.is_empty() {
        return;
    }
    if segs.len() == 1 {
        let s = segs[0];
        out.push(WitSegF32 {
            w0: norm_f32(s.w0.max(0.0)),
            l: norm_f32(s.l.max(0.0)),
            z: s.z,
        });
        return;
    }
    tmp.clear();
    tmp.reserve(segs.len());
    for &s in segs {
        let w0 = norm_f32(s.w0.max(0.0));
        let l = norm_f32(s.l.max(0.0));
        tmp.push(WitSeg {
            w0: f64::from(w0),
            l: f64::from(l),
            z: s.z,
        });
    }
    tmp.sort_unstable_by(|a, b| {
        b.l.total_cmp(&a.l)
            .then_with(|| a.w0.total_cmp(&b.w0))
            .then_with(|| (b.z == WIT_DIRECT).cmp(&(a.z == WIT_DIRECT)))
    });
    hull.clear();
    for &c in tmp.iter() {
        push_hull_wit(hull, c, d_min, d_max);
    }
    for &s in hull.iter() {
        out.push(WitSegF32 {
            w0: norm_f32(s.w0),
            l: norm_f32(s.l),
            z: s.z,
        });
    }
}

/// Exact lower envelope of two already-valid envelope slices `a` and `b` on `[d_min, d_max]`.
pub(crate) fn env_min_slices(a: &[Seg], b: &[Seg], d_min: f64, d_max: f64, out: &mut Vec<Seg>) {
    out.clear();
    if a.is_empty() {
        out.extend_from_slice(b);
        return;
    }
    if b.is_empty() {
        out.extend_from_slice(a);
        return;
    }
    if a.len() == 1 && b.len() == 1 {
        let sa = a[0];
        let sb = b[0];
        let (first, second) = if sa.l > sb.l || (sa.l == sb.l && sa.w0 <= sb.w0) {
            (sa, sb)
        } else {
            (sb, sa)
        };
        out.push(first);
        push_hull(out, second, d_min, d_max);
        return;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        let take_a = a[i].l > b[j].l || (a[i].l == b[j].l && a[i].w0 <= b[j].w0);
        if take_a {
            push_hull(out, a[i], d_min, d_max);
            i += 1;
        } else {
            push_hull(out, b[j], d_min, d_max);
            j += 1;
        }
    }
    while i < a.len() {
        push_hull(out, a[i], d_min, d_max);
        i += 1;
    }
    while j < b.len() {
        push_hull(out, b[j], d_min, d_max);
        j += 1;
    }
}

fn env_min_wit_slices(a: &[WitSeg], b: &[WitSeg], d_min: f64, d_max: f64, out: &mut Vec<WitSeg>) {
    out.clear();
    if a.is_empty() {
        out.extend_from_slice(b);
        return;
    }
    if b.is_empty() {
        out.extend_from_slice(a);
        return;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        let take_a = a[i].l > b[j].l || (a[i].l == b[j].l && a[i].w0 <= b[j].w0);
        if take_a {
            push_hull_wit(out, a[i], d_min, d_max);
            i += 1;
        } else {
            push_hull_wit(out, b[j], d_min, d_max);
            j += 1;
        }
    }
    while i < a.len() {
        push_hull_wit(out, a[i], d_min, d_max);
        i += 1;
    }
    while j < b.len() {
        push_hull_wit(out, b[j], d_min, d_max);
        j += 1;
    }
}

fn env_min_wit_with_new(a: &[WitSeg], b: &[Seg], b_z: u32, d_min: f64, d_max: f64, out: &mut Vec<WitSeg>) {
    out.clear();
    if a.is_empty() {
        out.reserve(b.len());
        for &s in b {
            out.push(WitSeg::from_seg(s, b_z));
        }
        return;
    }
    if b.is_empty() {
        out.extend_from_slice(a);
        return;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        let take_a = a[i].l > b[j].l || (a[i].l == b[j].l && a[i].w0 <= b[j].w0);
        if take_a {
            push_hull_wit(out, a[i], d_min, d_max);
            i += 1;
        } else {
            push_hull_wit(out, WitSeg::from_seg(b[j], b_z), d_min, d_max);
            j += 1;
        }
    }
    while i < a.len() {
        push_hull_wit(out, a[i], d_min, d_max);
        i += 1;
    }
    while j < b.len() {
        push_hull_wit(out, WitSeg::from_seg(b[j], b_z), d_min, d_max);
        j += 1;
    }
}

/// Rung-pinned relative-`eps` thinning of a valid concave lower envelope `segs`
/// on `[d_min, d_max]` using reusable `ThinScratch`.
///
/// Guarantees:
/// 1. Every `r` in `pin_rungs` (within `[d_min, d_max]`) preserves its exact winning segment (`0.000%` error).
/// 2. Every index `i` where `forced_keep_mask[i]` is `true` is unconditionally preserved.
/// 3. For all `d in [d_min, d_max]`: `eval(segs, d) <= eval(thinned, d) <= (1 + eps) * eval(segs, d)`.
///
/// Chosen indices are stored strictly ascending in `sc.chosen`.
pub(crate) fn env_thin_rel_pinned_indices(
    segs: &[Seg],
    d_min: f64,
    d_max: f64,
    eps: f64,
    pin_rungs: &[f64],
    forced_keep_mask: Option<&[bool]>,
    sc: &mut ThinScratch,
) {
    let k = segs.len();
    sc.chosen.clear();
    if k == 0 {
        return;
    }
    if k == 1 || eps <= 0.0 {
        sc.chosen.extend(0..k);
        return;
    }

    let factor = 1.0 + eps;
    sc.bp.clear();
    sc.bp.reserve(k + 1);
    sc.bp.push(d_min);
    for i in 0..k - 1 {
        let prev = sc.bp[i];
        let x = if segs[i].l > segs[i + 1].l {
            seg_intersect(segs[i], segs[i + 1]).clamp(prev, d_max)
        } else {
            prev
        };
        sc.bp.push(x);
    }
    sc.bp.push(d_max);

    sc.keep.clear();
    sc.keep.resize(k, false);
    if let Some(mask) = forced_keep_mask {
        for (dst, &m) in sc.keep.iter_mut().zip(mask.iter()) {
            if m {
                *dst = true;
            }
        }
    }
    for &r in pin_rungs {
        if r >= d_min - 1e-9 && r <= d_max + 1e-9 {
            let mut best_i = 0usize;
            let mut best_v = segs[0].eval(r);
            for (i, &s) in segs.iter().enumerate().skip(1) {
                let v = s.eval(r);
                if v < best_v {
                    best_v = v;
                    best_i = i;
                }
            }
            sc.keep[best_i] = true;
        }
    }

    sc.intervals.clear();
    sc.intervals.reserve(k);
    for i in 0..k {
        let si = segs[i];
        let mut l_bound = d_min;
        let mut j = i;
        while j > 0 {
            let prev = j - 1;
            let sj = segs[prev];
            let x_left = sc.bp[prev];
            if si.eval(x_left) <= factor * sj.eval(x_left) {
                j = prev;
                continue;
            }
            let denom = factor * sj.l - si.l;
            if denom > 0.0 {
                l_bound = ((si.w0 - factor * sj.w0) / denom).clamp(x_left, sc.bp[j]);
            } else {
                l_bound = sc.bp[j];
            }
            break;
        }
        let mut r_bound = d_max;
        let mut j = i + 1;
        while j < k {
            let sj = segs[j];
            let x_right = sc.bp[j + 1];
            if si.eval(x_right) <= factor * sj.eval(x_right) {
                j += 1;
                continue;
            }
            let denom = si.l - factor * sj.l;
            if denom > 0.0 {
                r_bound = ((factor * sj.w0 - si.w0) / denom).clamp(sc.bp[j], x_right);
            } else {
                r_bound = sc.bp[j];
            }
            break;
        }
        sc.intervals.push((l_bound, r_bound));
    }

    let eps_d = 1e-11 * (d_max - d_min).max(1.0);
    let mut cur = d_min;
    while cur < d_max - eps_d {
        let mut extended = true;
        while extended {
            extended = false;
            for i in 0..k {
                if sc.keep[i] {
                    let (li, ri) = sc.intervals[i];
                    if li <= cur + eps_d && ri > cur + eps_d {
                        cur = ri;
                        extended = true;
                    }
                }
            }
        }
        if cur >= d_max - eps_d {
            break;
        }
        let mut best_idx = usize::MAX;
        let mut best_r = cur;
        for (i, &(li, ri)) in sc.intervals.iter().enumerate().take(k) {
            if li <= cur + eps_d && ri > best_r {
                best_r = ri;
                best_idx = i;
            }
        }
        if best_idx == usize::MAX {
            let fallback = sc.bp[1..].partition_point(|&b| b <= cur).min(k - 1);
            sc.keep[fallback] = true;
            cur = sc.bp[fallback + 1].max(cur + eps_d);
        } else {
            sc.keep[best_idx] = true;
            cur = best_r;
        }
    }

    for (i, &kept) in sc.keep.iter().enumerate() {
        if kept {
            sc.chosen.push(i);
        }
    }
    if sc.chosen.is_empty() {
        sc.chosen.push(0);
    }
}

#[cfg(test)]
pub(crate) fn env_thin_rel_pinned(segs: &[Seg], d_min: f64, d_max: f64, eps: f64, pin_rungs: &[f64], forced_keep_mask: Option<&[bool]>) -> Vec<Seg> {
    let mut sc = ThinScratch::default();
    env_thin_rel_pinned_indices(segs, d_min, d_max, eps, pin_rungs, forced_keep_mask, &mut sc);
    sc.chosen.iter().map(|&i| segs[i]).collect()
}

#[inline]
fn apply_online_guard_segs(buf: &mut Vec<Seg>, d_min: f64, d_max: f64, guard: OnlineGuard<'_>, thin_sc: &mut ThinScratch) {
    if !guard.should_thin(buf.len()) {
        return;
    }
    env_thin_rel_pinned_indices(buf, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
    if thin_sc.chosen.len() < buf.len() {
        for (dst_i, &src_i) in thin_sc.chosen.iter().enumerate() {
            buf[dst_i] = buf[src_i];
        }
        buf.truncate(thin_sc.chosen.len());
    }
}

#[inline]
fn apply_online_guard_wit(buf: &mut Vec<WitSeg>, d_min: f64, d_max: f64, guard: OnlineGuard<'_>, thin_sc: &mut ThinScratch) {
    if !guard.should_thin(buf.len()) {
        return;
    }
    thin_sc.seg_tmp.clear();
    thin_sc.seg_tmp.reserve(buf.len());
    for s in buf.iter() {
        thin_sc.seg_tmp.push(s.seg());
    }
    let segs = std::mem::take(&mut thin_sc.seg_tmp);
    env_thin_rel_pinned_indices(&segs, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
    thin_sc.seg_tmp = segs;
    if thin_sc.chosen.len() < buf.len() {
        for (dst_i, &src_i) in thin_sc.chosen.iter().enumerate() {
            buf[dst_i] = buf[src_i];
        }
        buf.truncate(thin_sc.chosen.len());
    }
}

/// Fast in-place `dst = env_min(dst, One(sb))`. Returns `true` if `dst` changed.
#[inline]
pub(crate) fn env_min_assign_one(
    dst: &mut Env,
    sb: Seg,
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<Seg>,
    thin_sc: &mut ThinScratch,
) -> bool {
    match dst {
        Env::Inf => {
            *dst = Env::One(sb);
            true
        }
        Env::One(a) => {
            let sa = *a;
            let a_lo = sa.eval(d_min);
            let a_hi = sa.eval(d_max);
            let b_lo = sb.eval(d_min);
            let b_hi = sb.eval(d_max);
            let tol_lo = EPS_NUM_REL * a_lo.min(b_lo).max(1.0);
            let tol_hi = EPS_NUM_REL * a_hi.min(b_hi).max(1.0);
            if a_lo <= b_lo + tol_lo && a_hi <= b_hi + tol_hi {
                return false;
            }
            if b_lo <= a_lo + tol_lo && b_hi <= a_hi + tol_hi {
                *a = sb;
                return true;
            }
            let (first, second) = if sa.l > sb.l { (sa, sb) } else { (sb, sa) };
            if guard.should_thin(2) {
                let pair = [first, second];
                env_thin_rel_pinned_indices(&pair, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
                if thin_sc.chosen.len() == 1 {
                    let chosen = pair[thin_sc.chosen[0]];
                    if chosen == sa {
                        return false;
                    }
                    *a = chosen;
                    return true;
                }
            }
            *dst = Env::Two([first, second]);
            true
        }
        Env::Two(pair) => {
            let b_lo = sb.eval(d_min);
            let b_hi = sb.eval(d_max);
            let v0_lo = pair[0].eval(d_min);
            let v1_hi = pair[1].eval(d_max);
            if sb.l <= pair[1].l && b_hi >= v1_hi - EPS_NUM_REL * v1_hi.min(b_hi).max(1.0) {
                return false;
            }
            if sb.l >= pair[0].l && b_lo >= v0_lo - EPS_NUM_REL * v0_lo.min(b_lo).max(1.0) && b_hi >= v1_hi - EPS_NUM_REL * v1_hi.min(b_hi).max(1.0) {
                return false;
            }
            env_min_slices(pair.as_slice(), std::slice::from_ref(&sb), d_min, d_max, scratch);
            apply_online_guard_segs(scratch, d_min, d_max, guard, thin_sc);
            if scratch.len() == 2 && scratch.as_slice() == pair.as_slice() {
                return false;
            }
            match scratch.len() {
                0 => *dst = Env::Inf,
                1 => *dst = Env::One(scratch[0]),
                2 => *pair = [scratch[0], scratch[1]],
                _ => *dst = Env::Many(scratch.clone()),
            }
            true
        }
        Env::Many(v) => {
            let old_len = v.len();
            let b_lo = sb.eval(d_min);
            let b_hi = sb.eval(d_max);
            let v0_lo = v[0].eval(d_min);
            let vl_hi = v[old_len - 1].eval(d_max);
            if sb.l <= v[old_len - 1].l && b_hi >= vl_hi - EPS_NUM_REL * vl_hi.min(b_hi).max(1.0) {
                return false;
            }
            if sb.l >= v[0].l && b_lo >= v0_lo - EPS_NUM_REL * v0_lo.min(b_lo).max(1.0) && b_hi >= vl_hi - EPS_NUM_REL * vl_hi.min(b_hi).max(1.0) {
                return false;
            }
            env_min_slices(v, std::slice::from_ref(&sb), d_min, d_max, scratch);
            apply_online_guard_segs(scratch, d_min, d_max, guard, thin_sc);
            if scratch.len() == old_len && scratch.as_slice() == v.as_slice() {
                return false;
            }
            match scratch.len() {
                0 => *dst = Env::Inf,
                1 => *dst = Env::One(scratch[0]),
                2 => *dst = Env::Two([scratch[0], scratch[1]]),
                _ => {
                    v.clear();
                    v.extend_from_slice(scratch);
                }
            }
            true
        }
    }
}

/// In-place `dst = env_min(dst, src)`. Returns `true` if `dst` changed.
#[inline]
pub(crate) fn env_min_assign_slice(
    dst: &mut Env,
    src: &[Seg],
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<Seg>,
    thin_sc: &mut ThinScratch,
) -> bool {
    if src.is_empty() {
        return false;
    }
    if src.len() == 1 {
        return env_min_assign_one(dst, src[0], d_min, d_max, guard, scratch, thin_sc);
    }
    match dst {
        Env::Inf => {
            scratch.clear();
            scratch.extend_from_slice(src);
            apply_online_guard_segs(scratch, d_min, d_max, guard, thin_sc);
            *dst = Env::from_slice(scratch);
            true
        }
        _ => {
            env_min_slices(dst.as_slice(), src, d_min, d_max, scratch);
            apply_online_guard_segs(scratch, d_min, d_max, guard, thin_sc);
            let old = dst.as_slice();
            if scratch.len() == old.len() && scratch.as_slice() == old {
                return false;
            }
            match (dst, scratch.len()) {
                (d, 0) => *d = Env::Inf,
                (d, 1) => *d = Env::One(scratch[0]),
                (d, 2) => *d = Env::Two([scratch[0], scratch[1]]),
                (Env::Many(v), _) => {
                    v.clear();
                    v.extend_from_slice(scratch);
                }
                (d, _) => *d = Env::Many(scratch.clone()),
            }
            true
        }
    }
}

/// In-place `dst = env_min(dst, One(sb))` on witnessed `WitEnv`.
/// Returns `true` if `dst` changed.
#[inline]
pub(crate) fn env_min_assign_wit_one(
    dst: &mut WitEnv,
    sb: WitSeg,
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<WitSeg>,
    thin_sc: &mut ThinScratch,
) -> bool {
    match dst {
        WitEnv::Inf => {
            *dst = WitEnv::One(sb);
            true
        }
        WitEnv::One(a) => {
            let sa = *a;
            let a_lo = sa.eval(d_min);
            let a_hi = sa.eval(d_max);
            let b_lo = sb.eval(d_min);
            let b_hi = sb.eval(d_max);
            let tol_lo = EPS_NUM_REL * a_lo.min(b_lo).max(1.0);
            let tol_hi = EPS_NUM_REL * a_hi.min(b_hi).max(1.0);
            if a_lo <= b_lo + tol_lo && a_hi <= b_hi + tol_hi {
                if sb.z == WIT_DIRECT && sa.z != WIT_DIRECT && b_lo <= a_lo + tol_lo && b_hi <= a_hi + tol_hi {
                    *a = sb;
                    return true;
                }
                return false;
            }
            if b_lo <= a_lo + tol_lo && b_hi <= a_hi + tol_hi {
                *a = sb;
                return true;
            }
            let (first, second) = if sa.l > sb.l { (sa, sb) } else { (sb, sa) };
            if guard.should_thin(2) {
                let pair = [first.seg(), second.seg()];
                env_thin_rel_pinned_indices(&pair, d_min, d_max, guard.eps, guard.pin_rungs, None, thin_sc);
                if thin_sc.chosen.len() == 1 {
                    let chosen = if thin_sc.chosen[0] == 0 { first } else { second };
                    if chosen == sa {
                        return false;
                    }
                    *a = chosen;
                    return true;
                }
            }
            *dst = WitEnv::Many(vec![first, second]);
            true
        }
        WitEnv::Many(v) => {
            let b_lo = sb.eval(d_min);
            let b_hi = sb.eval(d_max);
            let vl_hi = v[v.len() - 1].eval(d_max);
            if sb.z != WIT_DIRECT {
                if sb.l <= v[v.len() - 1].l && b_hi >= vl_hi - EPS_NUM_REL * vl_hi.min(b_hi).max(1.0) {
                    return false;
                }
                let v0_lo = v[0].eval(d_min);
                if sb.l >= v[0].l && b_lo >= v0_lo - EPS_NUM_REL * v0_lo.min(b_lo).max(1.0) {
                    return false;
                }
            }
            env_min_wit_slices(v, std::slice::from_ref(&sb), d_min, d_max, scratch);
            apply_online_guard_wit(scratch, d_min, d_max, guard, thin_sc);
            if scratch.as_slice() == v.as_slice() {
                return false;
            }
            match scratch.len() {
                0 => *dst = WitEnv::Inf,
                1 => *dst = WitEnv::One(scratch[0]),
                _ => {
                    v.clear();
                    v.extend_from_slice(scratch);
                }
            }
            true
        }
    }
}

/// In-place `dst = env_min(dst, src)` for witnessed `WitEnv` + witnessed slice.
#[inline]
pub(crate) fn env_min_assign_wit_slice(
    dst: &mut WitEnv,
    src: &[WitSeg],
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<WitSeg>,
    thin_sc: &mut ThinScratch,
) {
    if src.is_empty() {
        return;
    }
    if src.len() == 1 {
        env_min_assign_wit_one(dst, src[0], d_min, d_max, guard, scratch, thin_sc);
        return;
    }
    match dst {
        WitEnv::Inf => {
            scratch.clear();
            scratch.extend_from_slice(src);
            apply_online_guard_wit(scratch, d_min, d_max, guard, thin_sc);
            *dst = WitEnv::from_slice(scratch);
        }
        _ => {
            env_min_wit_slices(dst.as_slice(), src, d_min, d_max, scratch);
            apply_online_guard_wit(scratch, d_min, d_max, guard, thin_sc);
            match (dst, scratch.len()) {
                (d, 0) => *d = WitEnv::Inf,
                (d, 1) => *d = WitEnv::One(scratch[0]),
                (WitEnv::Many(v), _) => {
                    v.clear();
                    v.extend_from_slice(scratch);
                }
                (d, _) => *d = WitEnv::Many(scratch.clone()),
            }
        }
    }
}

/// In-place `dst = env_min(dst, src_stamped_with_z)` for Schur complement updates.
/// Returns `true` if `dst` changed.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn env_min_assign_wit_new_slice(
    dst: &mut WitEnv,
    src: &[Seg],
    src_z: u32,
    d_min: f64,
    d_max: f64,
    guard: OnlineGuard<'_>,
    scratch: &mut Vec<WitSeg>,
    thin_sc: &mut ThinScratch,
) -> bool {
    if src.is_empty() {
        return false;
    }
    if src.len() == 1 {
        return env_min_assign_wit_one(dst, WitSeg::from_seg(src[0], src_z), d_min, d_max, guard, scratch, thin_sc);
    }
    match dst {
        WitEnv::Inf => {
            scratch.clear();
            scratch.reserve(src.len());
            for &s in src {
                scratch.push(WitSeg::from_seg(s, src_z));
            }
            apply_online_guard_wit(scratch, d_min, d_max, guard, thin_sc);
            *dst = WitEnv::from_slice(scratch);
            true
        }
        _ => {
            env_min_wit_with_new(dst.as_slice(), src, src_z, d_min, d_max, scratch);
            apply_online_guard_wit(scratch, d_min, d_max, guard, thin_sc);
            if scratch.as_slice() == dst.as_slice() {
                return false;
            }
            match (dst, scratch.len()) {
                (d, 0) => *d = WitEnv::Inf,
                (d, 1) => *d = WitEnv::One(scratch[0]),
                (WitEnv::Many(v), _) => {
                    v.clear();
                    v.extend_from_slice(scratch);
                }
                (d, _) => *d = WitEnv::Many(scratch.clone()),
            }
            true
        }
    }
}

/// Exact Minkowski sum `E1 + E2` on `[d_min, d_max]` via O(|E1| + |E2|) two-pointer breakpoint sweep.
pub(crate) fn env_add_slices(a: &[Seg], b: &[Seg], d_min: f64, d_max: f64, out: &mut Vec<Seg>) {
    out.clear();
    if a.is_empty() || b.is_empty() {
        return;
    }
    if a.len() == 1 && b.len() == 1 {
        out.push(a[0].add(b[0]));
        return;
    }
    if a.len() == 1 {
        let sa = a[0];
        out.reserve(b.len());
        for &sb in b {
            out.push(sa.add(sb));
        }
        return;
    }
    if b.len() == 1 {
        let sb = b[0];
        out.reserve(a.len());
        for &sa in a {
            out.push(sa.add(sb));
        }
        return;
    }
    let na = a.len();
    let nb = b.len();
    let mut i = 0usize;
    let mut j = 0usize;
    let tie = 1e-11 * (d_max - d_min).max(1.0);
    let mut xa = seg_intersect(a[0], a[1]);
    let mut xb = seg_intersect(b[0], b[1]);
    push_hull(out, a[0].add(b[0]), d_min, d_max);
    while i + 1 < na || j + 1 < nb {
        if xa < xb - tie {
            i += 1;
            xa = if i + 1 < na { seg_intersect(a[i], a[i + 1]) } else { f64::INFINITY };
        } else if xb < xa - tie {
            j += 1;
            xb = if j + 1 < nb { seg_intersect(b[j], b[j + 1]) } else { f64::INFINITY };
        } else {
            if i + 1 < na {
                i += 1;
                xa = if i + 1 < na { seg_intersect(a[i], a[i + 1]) } else { f64::INFINITY };
            }
            if j + 1 < nb {
                j += 1;
                xb = if j + 1 < nb { seg_intersect(b[j], b[j + 1]) } else { f64::INFINITY };
            }
        }
        push_hull(out, a[i].add(b[j]), d_min, d_max);
    }
}

/// Exact Minkowski sum of `a: &[Seg]` and `b: &[WitSeg]`, outputting plain `Seg`.
#[inline]
pub(crate) fn env_add_seg_and_wit(a: &[Seg], b: &[WitSeg], d_min: f64, d_max: f64, out: &mut Vec<Seg>) {
    out.clear();
    if a.is_empty() || b.is_empty() {
        return;
    }
    if a.len() == 1 && b.len() == 1 {
        out.push(a[0].add(b[0].seg()));
        return;
    }
    if a.len() == 1 {
        let sa = a[0];
        out.reserve(b.len());
        for &sb in b {
            out.push(sa.add(sb.seg()));
        }
        return;
    }
    if b.len() == 1 {
        let sb = b[0].seg();
        out.reserve(a.len());
        for &sa in a {
            out.push(sa.add(sb));
        }
        return;
    }
    let na = a.len();
    let nb = b.len();
    let mut i = 0usize;
    let mut j = 0usize;
    let tie = 1e-11 * (d_max - d_min).max(1.0);
    let mut xa = seg_intersect(a[0], a[1]);
    let mut xb = seg_intersect(b[0].seg(), b[1].seg());
    push_hull(out, a[0].add(b[0].seg()), d_min, d_max);
    while i + 1 < na || j + 1 < nb {
        if xa < xb - tie {
            i += 1;
            xa = if i + 1 < na { seg_intersect(a[i], a[i + 1]) } else { f64::INFINITY };
        } else if xb < xa - tie {
            j += 1;
            xb = if j + 1 < nb {
                seg_intersect(b[j].seg(), b[j + 1].seg())
            } else {
                f64::INFINITY
            };
        } else {
            if i + 1 < na {
                i += 1;
                xa = if i + 1 < na { seg_intersect(a[i], a[i + 1]) } else { f64::INFINITY };
            }
            if j + 1 < nb {
                j += 1;
                xb = if j + 1 < nb {
                    seg_intersect(b[j].seg(), b[j + 1].seg())
                } else {
                    f64::INFINITY
                };
            }
        }
        push_hull(out, a[i].add(b[j].seg()), d_min, d_max);
    }
}

/// Exact Minkowski sum of `a: &[WitSeg]` and `b: &[Seg]`, outputting plain `Seg`.
#[inline]
pub(crate) fn env_add_wit_and_seg(a: &[WitSeg], b: &[Seg], d_min: f64, d_max: f64, out: &mut Vec<Seg>) {
    env_add_seg_and_wit(b, a, d_min, d_max, out);
}

/// Adds constant `c` (slope 0) to every segment of `a`.
#[inline]
pub(crate) fn env_add_const(a: &[Seg], c: f64, out: &mut Vec<Seg>) {
    out.clear();
    if a.is_empty() || !c.is_finite() {
        return;
    }
    out.reserve(a.len());
    for &s in a {
        out.push(Seg { w0: s.w0 + c, l: s.l });
    }
}

/// Adds constant `c` (slope 0) to every segment of witnessed slice `a`, outputting plain `Seg`.
#[inline]
pub(crate) fn env_add_wit_const(a: &[WitSeg], c: f64, out: &mut Vec<Seg>) {
    out.clear();
    if a.is_empty() || !c.is_finite() {
        return;
    }
    out.reserve(a.len());
    for &s in a {
        out.push(Seg { w0: s.w0 + c, l: s.l });
    }
}

// ============================================================================
// Tagged Envelopes (for Exact Phase-1 Local Dominance Pruning)
// ============================================================================

#[derive(Clone, Copy, Debug)]
pub(crate) struct TaggedSeg {
    pub(crate) seg: Seg,
    /// Originating `(a, b, seg_idx)` packed as `(a << 32) | (b << 16) | seg_idx`.
    pub(crate) tag: u64,
}

#[inline(always)]
pub(crate) fn pack_tag(a: u16, b: u16, seg_idx: u16) -> u64 {
    ((a as u64) << 32) | ((b as u64) << 16) | (seg_idx as u64)
}

#[inline(always)]
pub(crate) fn unpack_tag(tag: u64) -> (u16, u16, u16) {
    (((tag >> 32) & 0xFFFF) as u16, ((tag >> 16) & 0xFFFF) as u16, (tag & 0xFFFF) as u16)
}

#[inline]
fn push_hull_tagged(stack: &mut Vec<TaggedSeg>, c: TaggedSeg, d_min: f64, d_max: f64) {
    let c_lo = c.seg.eval(d_min);
    let c_hi = c.seg.eval(d_max);
    loop {
        let Some(&top) = stack.last() else {
            stack.push(c);
            return;
        };
        let top_lo = top.seg.eval(d_min);
        let top_hi = top.seg.eval(d_max);
        let tol_hi = EPS_NUM_REL * top_hi.min(c_hi).max(1.0);
        if c_hi >= top_hi - tol_hi {
            return;
        }
        let tol_lo = EPS_NUM_REL * top_lo.min(c_lo).max(1.0);
        if c_lo <= top_lo + tol_lo {
            stack.pop();
            continue;
        }
        debug_assert!(top.seg.l > c.seg.l);
        if stack.len() >= 2 {
            let prev = stack[stack.len() - 2].seg;
            let dl_pt = prev.l - top.seg.l;
            let dl_tc = top.seg.l - c.seg.l;
            let det = (c.seg.w0 - top.seg.w0) * dl_pt - (top.seg.w0 - prev.w0) * dl_tc;
            if det <= 0.0 {
                stack.pop();
                continue;
            }
            let dl_pc = prev.l - c.seg.l;
            let top_star_scaled = top.seg.w0 * dl_pc + top.seg.l * (c.seg.w0 - prev.w0);
            if det <= EPS_NUM_REL * top_star_scaled.max(dl_pc) {
                stack.pop();
                continue;
            }
        }
        stack.push(c);
        return;
    }
}

pub(crate) fn build_tagged_envelope(cands: &mut [TaggedSeg], d_min: f64, d_max: f64, out: &mut Vec<TaggedSeg>) {
    out.clear();
    if cands.is_empty() {
        return;
    }
    cands.sort_unstable_by(|a, b| {
        b.seg
            .l
            .total_cmp(&a.seg.l)
            .then_with(|| a.seg.w0.total_cmp(&b.seg.w0))
            .then_with(|| a.tag.cmp(&b.tag))
    });
    for &c in cands.iter() {
        push_hull_tagged(out, c, d_min, d_max);
    }
}

pub(crate) fn env_add_untagged_to_tagged(t: &[Seg], w: &[TaggedSeg], d_min: f64, d_max: f64, out: &mut Vec<TaggedSeg>) {
    if t.is_empty() || w.is_empty() {
        return;
    }
    if t.len() == 1 {
        let st = t[0];
        for &tw in w {
            out.push(TaggedSeg {
                seg: st.add(tw.seg),
                tag: tw.tag,
            });
        }
        return;
    }
    if w.len() == 1 {
        let tw = w[0];
        for &st in t {
            out.push(TaggedSeg {
                seg: st.add(tw.seg),
                tag: tw.tag,
            });
        }
        return;
    }
    let nt = t.len();
    let nw = w.len();
    let mut i = 0usize;
    let mut j = 0usize;
    let tie = 1e-11 * (d_max - d_min).max(1.0);
    out.push(TaggedSeg {
        seg: t[0].add(w[0].seg),
        tag: w[0].tag,
    });
    while i + 1 < nt || j + 1 < nw {
        let xt = if i + 1 < nt { seg_intersect(t[i], t[i + 1]) } else { f64::INFINITY };
        let xw = if j + 1 < nw { seg_intersect(w[j].seg, w[j + 1].seg) } else { f64::INFINITY };
        if xt < xw - tie {
            i += 1;
        } else if xw < xt - tie {
            j += 1;
        } else {
            if i + 1 < nt {
                i += 1;
            }
            if j + 1 < nw {
                j += 1;
            }
        }
        out.push(TaggedSeg {
            seg: t[i].add(w[j].seg),
            tag: w[j].tag,
        });
    }
}
