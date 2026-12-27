//! `SWTTCH03` Parametric Turn-Table CCH over `distance_influence`.
//!
//! Stores 1D piecewise-linear concave lower envelopes `C(d) = w0 + l * d` on
//! `[d_min, d_max]` directly inside a hybrid hot/cold junction-grouped layout
//! (`Hot: desc sub_size, desc rank` + `Cold: desc rank`), serving an entire
//! `distance_influence` interval (including exact pinned detour-cap rungs) from
//! a single sidecar.

pub mod customize;
pub(crate) mod envelope;
pub mod format;
pub(crate) mod spill;

#[cfg(test)]
mod tests;

use crate::cost::Params;
use anyhow::{Result, ensure};

/// Parametric hybrid hot/cold turn-table CCH sidecar magic (`<graph>.hier.<key_hash>.tt`).
pub const MAGIC_V3: &[u8; 8] = b"SWTTCH03";
/// Parametric hybrid hot/cold sidecar format version (`SWTTCH03`).
pub const FORMAT_V3: u32 = 3;

/// Default top-down relative-error thinning tolerance (`0.1%`).
pub const DEFAULT_PARAM_TD_EPS: f32 = 0.001;
/// Default online large-front thinning guard tolerance (`0.01%`).
///
/// Applied only inside elimination-tree subtrees with `sub_size >= 32,768`
/// after a dirty cell update (`len > online_min_segs`, collapsing `< 0.01%`
/// slivers back to inline `Env::Two` without heap allocation), while keeping
/// every pinned rung in `pin_rungs` `0.000%` exact.
pub const DEFAULT_PARAM_ONLINE_EPS: f32 = 1e-4;
/// Default minimum elimination-tree subtree size for enabling the online large-front guard.
pub const DEFAULT_PARAM_ONLINE_MIN_SUB: u32 = 32_768;
/// Default per-cell deferred segment threshold above which the online thinning guard triggers.
pub const DEFAULT_PARAM_ONLINE_MIN_SEGS: usize = 2;
/// Default exact-pinned detour-cap ladder rungs for Safer (`[200, 400, 800, 1600, 3200, 6400]`).
pub const DEFAULT_SAFER_PIN_RUNGS: [f32; 6] = [200.0, 400.0, 800.0, 1600.0, 3200.0, 6400.0];

pub use customize::{customize_parametric_dry_run_with_prep, customize_parametric_to_file_with_prep};
pub(crate) use format::eval_entry_mode;
pub use format::{
    ColdClimbBufV3, ColdClimbViewV3, ColdRecordDecodedV3, HotClimbViewV3, HotUnpackTailV3, SegF32, V3Data, V3DecodedEntry, V3DecodedSeg, V3LoopSpan,
    eval_entry_at, eval_entry_at_f64,
};

/// Parametric `distance_influence` range, thinning bounds, and exact-pinned
/// ladder rungs for a `SWTTCH03` sidecar.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ParametricSpec {
    pub d_min: f32,
    pub d_max: f32,
    pub td_eps: f32,
    /// Large-front online safety-guard thinning tolerance (`0.0` disables online
    /// thinning). Only triggers inside elimination-tree subtrees with
    /// `sub_size >= online_min_sub` when a cell exceeds `online_min_segs`
    /// segments; exact `0.000%` error is guaranteed at every `pin_rung`.
    pub online_eps: f32,
    pub online_min_sub: u32,
    pub online_min_segs: u32,
    pub pin_rungs: Vec<f32>,
}

impl ParametricSpec {
    /// Validates all range, tolerance, segment-guard, and pinned-rung invariants.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.d_min.is_finite() && self.d_max.is_finite() && self.d_min > 0.0 && self.d_min < self.d_max,
            "parametric spec requires finite 0.0 < d_min < d_max (got d_min={}, d_max={})",
            self.d_min,
            self.d_max
        );
        ensure!(
            self.td_eps.is_finite() && (0.0..=0.05).contains(&self.td_eps),
            "parametric spec requires finite 0.0 <= td_eps <= 0.05 (got {})",
            self.td_eps
        );
        ensure!(
            self.online_eps.is_finite() && self.online_eps >= 0.0 && self.online_eps <= self.td_eps,
            "parametric spec requires finite 0.0 <= online_eps <= td_eps (got online_eps={}, td_eps={})",
            self.online_eps,
            self.td_eps
        );
        ensure!(
            self.online_min_segs >= 2,
            "parametric spec requires online_min_segs >= 2 (got {})",
            self.online_min_segs
        );
        let mut prev: Option<f32> = None;
        for (i, &r) in self.pin_rungs.iter().enumerate() {
            ensure!(
                r.is_finite() && r >= self.d_min && r <= self.d_max,
                "parametric pin_rungs[{i}]={r} must be finite and inside [{}, {}]",
                self.d_min,
                self.d_max
            );
            if let Some(p) = prev {
                ensure!(p < r, "parametric pin_rungs must be strictly increasing (index {i}: {p} >= {r})");
            }
            prev = Some(r);
        }
        Ok(())
    }

    /// Canonical Safer specification covering `[200, 6400]` with all six
    /// detour-cap rungs pinned exact (`0.000%` error) and `0.1%` off-rung thinning.
    pub fn safer_default() -> Self {
        Self {
            d_min: 200.0,
            d_max: 6400.0,
            td_eps: DEFAULT_PARAM_TD_EPS,
            online_eps: DEFAULT_PARAM_ONLINE_EPS,
            online_min_sub: DEFAULT_PARAM_ONLINE_MIN_SUB,
            online_min_segs: DEFAULT_PARAM_ONLINE_MIN_SEGS as u32,
            pin_rungs: DEFAULT_SAFER_PIN_RUNGS.to_vec(),
        }
    }

    /// Builds a validated spec over `[d_min, d_max]` pinning `d_min`, `d_max`,
    /// `base.distance_influence` (if inside `[d_min, d_max]`), and every
    /// [`crate::plan::DETOUR_STEPS`] rung inside `[d_min, d_max]`, sorted and deduplicated.
    pub fn for_range(base: &Params, d_min: f32, d_max: f32) -> Result<Self> {
        ensure!(
            d_min.is_finite() && d_max.is_finite() && d_min > 0.0 && d_min < d_max,
            "parametric range requires finite 0.0 < d_min < d_max (got d_min={d_min}, d_max={d_max})"
        );
        let mut pin_rungs = Vec::with_capacity(crate::plan::DETOUR_STEPS.len() + 3);
        pin_rungs.push(d_min);
        pin_rungs.push(d_max);
        if base.distance_influence.is_finite() && base.distance_influence >= d_min && base.distance_influence <= d_max {
            pin_rungs.push(base.distance_influence);
        }
        for &step in &crate::plan::DETOUR_STEPS {
            if step >= d_min && step <= d_max {
                pin_rungs.push(step);
            }
        }
        pin_rungs.sort_by(f32::total_cmp);
        pin_rungs.dedup();
        let spec = Self {
            d_min,
            d_max,
            td_eps: DEFAULT_PARAM_TD_EPS,
            online_eps: DEFAULT_PARAM_ONLINE_EPS,
            online_min_sub: DEFAULT_PARAM_ONLINE_MIN_SUB,
            online_min_segs: DEFAULT_PARAM_ONLINE_MIN_SEGS as u32,
            pin_rungs,
        };
        spec.validate()?;
        Ok(spec)
    }

    /// Whether `d` is finite and lies inside `[d_min, d_max]`.
    #[inline]
    pub fn contains(&self, d: f32) -> bool {
        d.is_finite() && d >= self.d_min && d <= self.d_max
    }

    /// Whether `d` is guaranteed exact (`0.000%` thinning error) in this spec:
    /// either thinning is disabled (`td_eps == 0.0 && online_eps == 0.0`) or `d`
    /// matches one of `pin_rungs` within `1e-6 * d.max(1.0)`.
    #[inline]
    pub fn is_pinned_exact(&self, d: f32) -> bool {
        if !self.contains(d) {
            return false;
        }
        if self.td_eps == 0.0 && self.online_eps == 0.0 {
            return true;
        }
        let tol = 1e-6 * d.max(1.0);
        self.pin_rungs.iter().any(|&r| (d - r).abs() <= tol)
    }

    #[inline]
    pub(crate) fn pin_rungs_f64(&self) -> Vec<f64> {
        self.pin_rungs.iter().map(|&r| f64::from(r)).collect()
    }
}
