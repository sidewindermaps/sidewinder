//! Lowering bounds between routing models (`Params`).
//!
//! Computes multiplicative and additive lower-bound factors so searches using one
//! profile or hierarchy can produce admissible estimates for another.

use super::params::{ALLEY, CLASS_DIALS, Params, finite_f32_eq, min_secs_per_m};
use crate::kinds::RoadClass;

/// The most a rider's settings can multiply a stretch's priority by, so a
/// cost under the settings is never below the profile's own divided by this.
/// (A new rider's setting only ever raises costs.)
pub fn modifier_factor_max(p: &Params) -> f32 {
    let mut most = 1.0f32;
    if p.step_free {
        most *= 2.0 * 1.8; // a pedestrian street, smooth
    }
    if p.cargo && !p.alleycat {
        most *= 2.2 * 1.9; // a cycleway, on a bike route
    }
    if p.prefer_alleys && !p.alleycat {
        most *= p.alley_factor.max(1.0);
    }
    most *= match p.hills.as_str() {
        "avoid" => (1.3f32 * 1.2).powf(p.hills_strength.max(0.0)),
        // Over 6% all three slope rules apply, then max_slope, a bike route and a residential street.
        "seek" => (2.5f32 * 2.0 * 1.5 * 1.8 * 1.4 * 1.3).powf(p.hills_strength.max(0.0)),
        _ => 1.0,
    };
    most
}

/// Whether a model carries any of a rider's settings (`profile_only` drops them).
fn has_modifiers(p: &Params) -> bool {
    p.new_rider || p.cargo || p.prefer_alleys || p.hills != "any" || p.step_free
}

/// λ for a potential estimate: the most model
/// `t` can make any cost cheaper than model `s` does, from their
/// parameters alone, so a lower bound worked out under `s` and divided by
/// λ never overestimates a cost under `t`.
///
/// `turns`: the bound carries turn and crossing prices (a bike's weights
/// with each direction's least turn folded in, `hierarchy::customize`), so
/// a price `t` lowers raises λ too; without, prices are left out of both.
/// Walking sides only ever raise a walk's cost (`search::sides`), so neither
/// model's count. A rider's settings in `t` alone divide by the most they
/// lower a stretch (`modifier_factor_max`; none of them prices a turn);
/// settings in `s` must be `t`'s exactly. A drive's extras on motorways and
/// trunks only raise.
///
/// None where no finite λ holds: another mode or rules, a fact `t` reads
/// differently, a price cut to nothing, a busy grade eased, a drive's
/// extra lowered, or a setting `s` has that `t` doesn't.
pub fn lowering(s: &Params, t: &Params, turns: bool) -> Option<f32> {
    lowering_parts(s, t, turns).map(|l| l.lambda)
}

/// What `lowering` works out, in parts.
struct Lowering {
    /// λ itself.
    lambda: f32,
    /// The most `t` raises a stretch's priority over `s`'s, the rider's
    /// settings included, and the most it lowers a turn's price: the
    /// divisor before the distance influence is weighed.
    priority: f32,
    /// Each model's distance influence, weight a metre.
    per_m: (f32, f32),
}

fn lowering_parts(s: &Params, t: &Params, turns: bool) -> Option<Lowering> {
    if s.is_car() || t.is_car() {
        if !s.is_car() || !t.is_car() {
            return None;
        }
        let (rise, stretch, turn) = car_lowering_parts(s, t, turns, true, !turns)?;
        let lambda = stretch.max(turn);
        let priority = rise.max(turn);
        return (lambda.is_finite() && lambda >= 1.0 && priority.is_finite() && priority >= 1.0).then_some(Lowering {
            lambda,
            priority,
            per_m: (s.distance_influence / 1000.0, t.distance_influence / 1000.0),
        });
    }
    if !s.car_motorway_extra.is_finite()
        || !t.car_motorway_extra.is_finite()
        || !s.car_trunk_extra.is_finite()
        || !t.car_trunk_extra.is_finite()
        || t.car_motorway_extra < s.car_motorway_extra
        || t.car_trunk_extra < s.car_trunk_extra
    {
        return None;
    }
    let modifiers = if !has_modifiers(s) {
        modifier_factor_max(t)
    } else if s.new_rider == t.new_rider
        && s.cargo == t.cargo
        && s.prefer_alleys == t.prefer_alleys
        && finite_f32_eq(s.alley_factor, t.alley_factor)
        && s.hills == t.hills
        && finite_f32_eq(s.hills_strength, t.hills_strength)
        && s.step_free == t.step_free
    {
        1.0
    } else {
        return None;
    };
    let (rise, stretch, turn) = profile_lowering_parts_with(s, t, turns, true, true, !turns)?;
    let lambda = (stretch * modifiers).max(turn);
    let priority = (rise * modifiers).max(turn);
    (lambda.is_finite() && lambda >= 1.0 && priority.is_finite() && priority >= 1.0).then_some(Lowering {
        lambda,
        priority,
        per_m: (s.distance_influence / 1000.0, t.distance_influence / 1000.0),
    })
}

/// A bound worked out under model `s` as an estimate for model `t`:
/// divide it by the first number and add the second for every metre still to go. Every stretch's weight is its riding time over its
/// priority plus its length times the distance influence; `t` raises a
/// priority by at most Λ (the factors, the rider's settings, and with
/// `turns` the turn prices, as `lowering` has them), so a weight under
/// `t` is at least `s`'s divided by Λ plus (`t`'s distance influence less
/// `s`'s divided by Λ) a metre. Where that's more than nothing (a detour
/// cap's retry, a rider's setting, a dial that only raises the distance
/// influence), it's (Λ, that); otherwise (`lowering`'s λ, 0), the
/// distance influence folded into the divisor. None as `lowering`.
pub fn bound(s: &Params, t: &Params, turns: bool) -> Option<(f32, f32)> {
    let l = lowering_parts(s, t, turns)?;
    let (bs, bt) = l.per_m;
    // A little less, for the f32 sums the search makes of it.
    let more = (bt - bs / l.priority) * (1.0 - 1e-4);
    Some(if more > 0.0 { (l.priority, more) } else { (l.lambda, 0.0) })
}

#[derive(Clone, Copy)]
struct CompareMask {
    with_turns: bool,
    ignore_sides: bool,
    ignore_car_road_extras: bool,
    ignore_car_turns: bool,
    ignore_turns_flag: bool,
    ignore_crossings: bool,
}

/// Zero-allocation structural check matching what `comparable` leaves fixed:
/// every serialized field of `Params` not compared individually by
/// `profile_lowering_parts_with` must agree exactly.
fn same_comparable(s: &Params, t: &Params, mask: CompareMask) -> bool {
    // Exhaustive destructuring (no `..`): adding a field to `Params`
    // forces deciding here whether lowering compares or requires equality on it.
    let Params {
        rules: _,
        car_motorway_extra,
        car_trunk_extra,
        car_turn_extra,
        car_turn_per_km,
        car_turn_max,
        car_bend_extra,
        car_toll_priority,
        car_ferry_priority,
        new_rider: _,
        alleycat,
        alleycat_wrong_way,
        alleycat_footway,
        alleycat_alley,
        alleycat_private,
        alleycat_pedestrian,
        new_rider_secondary,
        cargo: _,
        prefer_alleys: _,
        alley_factor: _,
        hills: _,
        hills_strength: _,
        foot,
        sides,
        absent_side_factor,
        step_free: _,
        walk_slopes,
        distance_influence: _,
        turns,
        right: _,
        left: _,
        sharp_extra: _,
        u_turn: _,
        left_across_busy: _,
        left_across_busy_light: _,
        enter_busy: _,
        cross_busy: _,
        cross_busy_light: _,
        cross_moderate: _,
        through_busy: _,
        through_busy_light: _,
        bike_crossings,
        crossing_signal_radius,
        cross_stop_all_factor,
        cross_stop_approach_factor,
        long_leg_m: _,
        long_leg_weight: _,
        tile_leg_weight: _,
        detour_cap: _,
        detour_extra_m: _,
        busy_factor: _,
        busy_grade: _,
        moderate_factor: _,
        protected_as_cycleway,
        footway_factor: _,
        park_factor: _,
        vibrant_factor: _,
        beside_busy_factor: _,
        vibrant_busy_factor: _,
        sight_factor: _,
        places_vibrant: _,
        class_dials: _,
        fast_road_factor: _,
        wide_tertiary_factor: _,
        sidewalk_factor: _,
        quiet_unmarked_crossings: _,
        char_factors: _,
        char_max_boost: _,
        custom_char: _,
        char_tod_weights: _,
        custom: _,
    } = s;
    let Params {
        rules: _,
        car_motorway_extra: t_car_motorway_extra,
        car_trunk_extra: t_car_trunk_extra,
        car_turn_extra: t_car_turn_extra,
        car_turn_per_km: t_car_turn_per_km,
        car_turn_max: t_car_turn_max,
        car_bend_extra: t_car_bend_extra,
        car_toll_priority: t_car_toll_priority,
        car_ferry_priority: t_car_ferry_priority,
        new_rider: _,
        alleycat: t_alleycat,
        alleycat_wrong_way: t_alleycat_wrong_way,
        alleycat_footway: t_alleycat_footway,
        alleycat_alley: t_alleycat_alley,
        alleycat_private: t_alleycat_private,
        alleycat_pedestrian: t_alleycat_pedestrian,
        new_rider_secondary: t_new_rider_secondary,
        cargo: _,
        prefer_alleys: _,
        alley_factor: _,
        hills: _,
        hills_strength: _,
        foot: t_foot,
        sides: t_sides,
        absent_side_factor: t_absent_side_factor,
        step_free: _,
        walk_slopes: t_walk_slopes,
        distance_influence: _,
        turns: t_turns,
        right: _,
        left: _,
        sharp_extra: _,
        u_turn: _,
        left_across_busy: _,
        left_across_busy_light: _,
        enter_busy: _,
        cross_busy: _,
        cross_busy_light: _,
        cross_moderate: _,
        through_busy: _,
        through_busy_light: _,
        bike_crossings: t_bike_crossings,
        crossing_signal_radius: t_crossing_signal_radius,
        cross_stop_all_factor: t_cross_stop_all_factor,
        cross_stop_approach_factor: t_cross_stop_approach_factor,
        long_leg_m: _,
        long_leg_weight: _,
        tile_leg_weight: _,
        detour_cap: _,
        detour_extra_m: _,
        busy_factor: _,
        busy_grade: _,
        moderate_factor: _,
        protected_as_cycleway: t_protected_as_cycleway,
        footway_factor: _,
        park_factor: _,
        vibrant_factor: _,
        beside_busy_factor: _,
        vibrant_busy_factor: _,
        sight_factor: _,
        places_vibrant: _,
        class_dials: _,
        fast_road_factor: _,
        wide_tertiary_factor: _,
        sidewalk_factor: _,
        quiet_unmarked_crossings: _,
        char_factors: _,
        char_max_boost: _,
        custom_char: _,
        char_tod_weights: _,
        custom: _,
    } = t;

    (mask.ignore_car_road_extras || (finite_f32_eq(*car_motorway_extra, *t_car_motorway_extra) && finite_f32_eq(*car_trunk_extra, *t_car_trunk_extra)))
        && finite_f32_eq(*car_toll_priority, *t_car_toll_priority)
        && finite_f32_eq(*car_ferry_priority, *t_car_ferry_priority)
        && (mask.ignore_car_turns
            || (finite_f32_eq(*car_turn_extra, *t_car_turn_extra)
                && finite_f32_eq(*car_turn_per_km, *t_car_turn_per_km)
                && finite_f32_eq(*car_turn_max, *t_car_turn_max)
                && finite_f32_eq(*car_bend_extra, *t_car_bend_extra)))
        && alleycat == t_alleycat
        && finite_f32_eq(*alleycat_wrong_way, *t_alleycat_wrong_way)
        && finite_f32_eq(*alleycat_footway, *t_alleycat_footway)
        && finite_f32_eq(*alleycat_alley, *t_alleycat_alley)
        && finite_f32_eq(*alleycat_private, *t_alleycat_private)
        && finite_f32_eq(*alleycat_pedestrian, *t_alleycat_pedestrian)
        && finite_f32_eq(*new_rider_secondary, *t_new_rider_secondary)
        && foot == t_foot
        && walk_slopes == t_walk_slopes
        && protected_as_cycleway == t_protected_as_cycleway
        && (!mask.with_turns
            || ((mask.ignore_sides || (sides == t_sides && finite_f32_eq(*absent_side_factor, *t_absent_side_factor)))
                && (mask.ignore_turns_flag || turns == t_turns)
                && (mask.ignore_crossings
                    || (bike_crossings == t_bike_crossings
                        && finite_f32_eq(*crossing_signal_radius, *t_crossing_signal_radius)
                        && finite_f32_eq(*cross_stop_all_factor, *t_cross_stop_all_factor)
                        && finite_f32_eq(*cross_stop_approach_factor, *t_cross_stop_approach_factor)))))
}

fn prices(p: &Params) -> [f32; 12] {
    [
        p.right,
        p.left,
        p.sharp_extra,
        p.u_turn,
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.through_busy,
        p.through_busy_light,
    ]
}

/// The profiles' half of `lowering`, rider's settings aside: (the most `t`
/// lowers a stretch's weight below `s`'s, the most it lowers a turn's or
/// crossing's price, 1 when `with_turns` is off). None when the two differ
/// in more than the fields compared one by one, or where no finite λ
/// holds (a price cut to nothing, a busy grade eased).
///
/// A stretch weight is seconds ÷ priority + metres × distance influence.
/// Priorities raised by at most λp (the product of the factors' rises, since
/// one stretch can be in a park, on a vibrant block and busy at once) cut the
/// first term by at most λp; a lower distance influence cuts the second.
/// Their ratio is largest on the cheapest-to-ride metre (`min_secs_per_m`).
pub fn profile_lowering(s: &Params, t: &Params, with_turns: bool) -> Option<(f32, f32)> {
    profile_lowering_parts(s, t, with_turns).map(|(_, stretch, turn)| (stretch, turn))
}

/// `profile_lowering`, with the priorities' rise (λp) first.
fn profile_lowering_parts(s: &Params, t: &Params, with_turns: bool) -> Option<(f32, f32, f32)> {
    profile_lowering_parts_with(s, t, with_turns, false, false, false)
}

#[inline]
fn car_road_extra(p: &Params, rc: usize) -> f32 {
    if rc == RoadClass::Motorway as usize {
        p.car_motorway_extra
    } else if rc == RoadClass::Trunk as usize {
        p.car_trunk_extra
    } else {
        0.0
    }
}

/// The highest effective priority multiplier any car stretch can reach under `p`.
pub(super) fn car_priority_max(p: &Params) -> f32 {
    let mut best_class = 1.0f32;
    for rc in 0..20usize {
        let extra = car_road_extra(p, rc).max(0.0);
        best_class = best_class.max(p.class_dials[rc] / (1.0 + extra));
    }
    best_class * p.car_toll_priority.max(1.0) * p.car_ferry_priority.max(1.0)
}

/// Car half of `lowering_parts` / `profile_lowering_parts_with`: exact
/// certified `(lp, stretch, turn)` between two car models.
pub(super) fn car_lowering_parts(s: &Params, t: &Params, with_turns: bool, allow_extra_change: bool, ignore_car_turns: bool) -> Option<(f32, f32, f32)> {
    if !s.is_car() || !t.is_car() || s.foot || t.foot {
        return None;
    }
    for v in [
        s.car_motorway_extra,
        t.car_motorway_extra,
        s.car_trunk_extra,
        t.car_trunk_extra,
        s.car_turn_extra,
        t.car_turn_extra,
        s.car_bend_extra,
        t.car_bend_extra,
        s.car_turn_per_km,
        t.car_turn_per_km,
        s.car_turn_max,
        t.car_turn_max,
    ] {
        if !v.is_finite() || v < 0.0 {
            return None;
        }
    }
    if !allow_extra_change {
        if !finite_f32_eq(s.car_motorway_extra, t.car_motorway_extra) || !finite_f32_eq(s.car_trunk_extra, t.car_trunk_extra) {
            return None;
        }
    } else if !t.custom && (t.car_motorway_extra < s.car_motorway_extra || t.car_trunk_extra < s.car_trunk_extra) {
        return None;
    }
    if !s.class_dials[ALLEY].is_finite() || !t.class_dials[ALLEY].is_finite() {
        return None;
    }
    let s_hills = if s.hills == "avoid" { s.hills_strength } else { 0.0 };
    let t_hills = if t.hills == "avoid" { t.hills_strength } else { 0.0 };
    if !s_hills.is_finite() || !t_hills.is_finite() || s_hills < 0.0 || t_hills < 0.0 || t_hills < s_hills {
        return None;
    }
    let mut class_rise = 1.0f32;
    for rc in 0..20usize {
        let (ds, dt) = (s.class_dials[rc], t.class_dials[rc]);
        if !(ds.is_finite() && dt.is_finite() && ds > 0.0 && dt >= 0.0) {
            return None;
        }
        let (es, et) = (car_road_extra(s, rc), car_road_extra(t, rc));
        if es == et {
            if dt > ds {
                class_rise = class_rise.max(dt / ds);
            }
        } else if dt > ds || et < es {
            // Effective priority on `rc` is `d / (1 + extra)`. When `dt > ds`
            // partially cancels `et > es`, guard against 1-ULP f32 rounding.
            let r = (f64::from(dt) / f64::from(ds)) * ((1.0 + f64::from(es)) / (1.0 + f64::from(et)));
            if r > 0.99999 {
                class_rise = class_rise.max((r.max(1.0) * (1.0 + 1e-6)) as f32);
            }
        }
    }
    let rise = |a: f32, b: f32| (a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0).then(|| (b / a).max(1.0));
    let lp = class_rise * rise(s.car_toll_priority, t.car_toll_priority)? * rise(s.car_ferry_priority, t.car_ferry_priority)?;
    let (bs, bt) = (s.distance_influence / 1000.0, t.distance_influence / 1000.0);
    if !(bs.is_finite() && bt.is_finite() && bs >= 0.0 && bt >= 0.0) {
        return None;
    }
    let stretch = if bt * lp >= bs {
        lp
    } else {
        let a = min_secs_per_m(s) * (1.0 - 1e-4);
        if a <= 0.0 && bt <= 0.0 {
            return None;
        }
        lp.max((a + bs) / (a / lp + bt))
    };
    let mut turn = 1.0f32;
    if with_turns {
        if s.u_turn.is_nan() || t.u_turn.is_nan() || s.u_turn < 0.0 || t.u_turn < 0.0 {
            return None;
        }
        if t.u_turn < s.u_turn {
            if t.u_turn <= 0.0 || !s.u_turn.is_finite() {
                return None;
            }
            turn = turn.max(s.u_turn / t.u_turn);
        }
        if !ignore_car_turns {
            for (a, b) in [
                (s.car_turn_extra, t.car_turn_extra),
                (s.car_bend_extra, t.car_bend_extra),
                (s.car_turn_per_km, t.car_turn_per_km),
            ] {
                if b < a {
                    if b <= 0.0 {
                        return None;
                    }
                    turn = turn.max(a / b);
                }
            }
            if s.car_turn_per_km > 0.0 && t.car_turn_max > 0.0 {
                if s.car_turn_max == 0.0 {
                    return None;
                }
                if t.car_turn_max < s.car_turn_max {
                    turn = turn.max(s.car_turn_max / t.car_turn_max);
                }
            }
        }
    }
    Some((lp, stretch, turn))
}

fn profile_lowering_parts_with(
    s: &Params,
    t: &Params,
    with_turns: bool,
    ignore_sides: bool,
    ignore_car_road_extras: bool,
    ignore_car_turns: bool,
) -> Option<(f32, f32, f32)> {
    if s.is_car() || t.is_car() {
        return car_lowering_parts(s, t, with_turns, ignore_car_road_extras, ignore_car_turns);
    }
    // Allow any compatible pair for a custom profile; built-in models stay
    // bounded by their own table and vibrant count.
    let any_pair = t.custom;
    if !any_pair && (s.rules != t.rules || s.places_vibrant != t.places_vibrant) {
        return None;
    }
    // Without turns `s` charges only U-turns, whatever `t` does at a junction.
    let ignore_turns_flag = with_turns && any_pair && !s.turns;
    // `s` prices no crossings (Direct): how `t` finds and prices its
    // crossings only adds to what `s` charges.
    let ignore_crossings = with_turns && any_pair && crossing_prices(s).iter().all(|&c| c == 0.0);
    if !same_comparable(
        s,
        t,
        CompareMask {
            with_turns,
            ignore_sides,
            ignore_car_road_extras,
            ignore_car_turns,
            ignore_turns_flag,
            ignore_crossings,
        },
    ) {
        return None;
    }
    if !s.busy_grade.is_finite() || !t.busy_grade.is_finite() || t.busy_grade > s.busy_grade {
        return None;
    }
    // The factors a stretch's priority can take together. On foot a busy
    // street's factor is one of two: beside a vibrant block or not.
    let rise = |a: f32, b: f32| (a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0).then(|| (b / a).max(1.0));
    let char_r = char_rise(s, t)?;
    let mut lp = rise(s.park_factor, t.park_factor)? * char_r * rise(s.sight_factor, t.sight_factor)?;
    lp *= street_rise(s, t)? * rise(s.fast_road_factor, t.fast_road_factor)?;
    if s.foot {
        lp *= rise(s.beside_busy_factor, t.beside_busy_factor)?.max(rise(s.vibrant_busy_factor, t.vibrant_busy_factor)?);
        // A sidewalk's factor, and an unmarked crosswalk over a quiet street
        // spared the walking rules' 0.4 (both flags can co-occur on one way).
        let quiet_cross = if t.quiet_unmarked_crossings && !s.quiet_unmarked_crossings {
            1.0 / 0.4
        } else {
            1.0
        };
        lp *= rise(s.sidewalk_factor, t.sidewalk_factor)? * quiet_cross;
    } else {
        // A stretch is ridden in busy, moderate or quiet traffic: one factor
        // at most (a custom profile's; a built-in's takes both, as before v2).
        let (busy, moderate) = (rise(s.busy_factor, t.busy_factor)?, rise(s.moderate_factor, t.moderate_factor)?);
        lp *= if any_pair { busy.max(moderate) } else { busy * moderate } * rise(s.footway_factor, t.footway_factor)?;
    }
    let (bs, bt) = (s.distance_influence / 1000.0, t.distance_influence / 1000.0);
    if !(bs.is_finite() && bt.is_finite() && bs >= 0.0 && bt >= 0.0) {
        return None;
    }
    let stretch = if bt * lp >= bs {
        lp
    } else {
        // The least riding time a metre costs under s, a little less for rounding.
        let a = min_secs_per_m(s) * (1.0 - 1e-4);
        if a <= 0.0 && bt <= 0.0 {
            return None;
        }
        lp.max((a + bs) / (a / lp + bt))
    };
    let mut turn = 1.0f32;
    if with_turns {
        for (a, b) in prices(s).into_iter().zip(prices(t)) {
            if a.is_nan() || b.is_nan() || a < 0.0 || b < 0.0 {
                return None;
            }
            if b < a {
                if b <= 0.0 {
                    return None;
                }
                turn = turn.max(a / b);
            }
        }
    }
    Some((lp, stretch, turn))
}

/// Certified worst-case ratio `t.char_priority(e) / s.char_priority(e)` across
/// all edges on both `.char`-loaded graphs and `.areas`-only fallback graphs.
fn char_rise(s: &Params, t: &Params) -> Option<f32> {
    if s.foot && s.places_vibrant != t.places_vibrant {
        // On foot without `.char`, `places_vibrant` also changes which busy factor applies.
        return None;
    }
    if !(s.char_max_boost.is_finite() && s.char_max_boost >= 1.0 && t.char_max_boost.is_finite() && t.char_max_boost >= 1.0) {
        return None;
    }
    if !(s.vibrant_factor.is_finite() && s.vibrant_factor > 0.0 && t.vibrant_factor.is_finite() && t.vibrant_factor >= 0.0) {
        return None;
    }
    if !s.all_char_factors().all(|f| f.is_finite() && f > 0.0) || !t.all_char_factors().all(|f| f.is_finite() && f >= 0.0) {
        return None;
    }
    let valid_tod = |tw: Option<[f32; 4]>| tw.is_none_or(|w| w.iter().all(|&x| x.is_finite() && x >= 0.0));
    if !valid_tod(s.char_tod_weights) || !valid_tod(t.char_tod_weights) {
        return None;
    }
    let same_tod = match (s.char_tod_weights, t.char_tod_weights) {
        (None, None) => true,
        (Some(a), Some(b)) => a.iter().zip(b).all(|(&x, y)| finite_f32_eq(x, y)),
        _ => false,
    };

    let s_vib = s.effective_vibrant_factor();
    let t_vib = t.effective_vibrant_factor();

    fn non_neutral_custom(cc: &[(String, f32)]) -> Vec<(&str, f32)> {
        let mut out: Vec<(&str, f32)> = cc.iter().filter(|(_, f)| *f != 1.0).map(|(k, f)| (k.as_str(), *f)).collect();
        out.sort_by(|a, b| a.0.cmp(b.0));
        out
    }
    let s_cc = non_neutral_custom(&s.custom_char);
    let t_cc = non_neutral_custom(&t.custom_char);
    let same_custom = s_cc.len() == t_cc.len() && s_cc.iter().zip(&t_cc).all(|((ka, va), (kb, vb))| ka == kb && finite_f32_eq(*va, *vb));
    let same_rest = s.char_factors[1..].iter().zip(&t.char_factors[1..]).all(|(&a, &b)| finite_f32_eq(a, b)) && same_custom;
    let same_vib = finite_f32_eq(s_vib, t_vib);
    let same_cap = finite_f32_eq(s.char_effective_cap(), t.char_effective_cap());

    if same_tod && same_vib && same_rest && same_cap && (s.places_vibrant == t.places_vibrant || s_vib == 1.0) {
        return Some(1.0);
    }

    // Tight single-channel bound when at most one built-in channel is non-neutral
    // across `s` and `t`, custom_char is empty on both, and time-of-day weights match
    // (or the sole active channel is waterfront, which is unaffected by time-of-day).
    if s_cc.is_empty() && t_cc.is_empty() {
        let mut active_slot: Option<usize> = None;
        let mut multi = false;
        let mut note = |idx: usize, sf: f32, tf: f32| {
            if sf != 1.0 || tf != 1.0 {
                if active_slot.is_some() {
                    multi = true;
                } else {
                    active_slot = Some(idx);
                }
            }
        };
        note(0, s_vib, t_vib);
        for i in 1..crate::graph::CHAR_CHANNELS {
            note(i, s.char_factors[i], t.char_factors[i]);
        }
        if !multi
            && let Some(idx) = active_slot
            && (same_tod || idx == crate::graph::CH_WATERFRONT)
            && (idx != 0 || s.places_vibrant == t.places_vibrant)
        {
            let (sf, tf) = if idx == 0 {
                (s_vib, t_vib)
            } else {
                (s.char_factors[idx], t.char_factors[idx])
            };
            let sc = s.char_effective_cap();
            let tc = t.char_effective_cap();
            let bound = if sf <= 1.0 && tf <= 1.0 {
                (tf / sf).max(1.0)
            } else if sf > 1.0 && tf <= 1.0 {
                1.0
            } else if sf <= 1.0 && tf > 1.0 {
                (tf.min(tc) / sf).max(1.0)
            } else if sf <= sc && tf <= tc {
                (tf / sf).max(1.0)
            } else {
                let general = (t.char_max() / s.char_min()).max(1.0);
                (tf / sf).max(tc / sc).max(1.0).min(general)
            };
            return bound.is_finite().then_some(bound);
        }
    }

    let s_min = s.char_min();
    let t_max = t.char_max();
    if !(s_min.is_finite() && s_min > 0.0 && t_max.is_finite() && t_max >= 0.0) {
        return None;
    }
    let ratio = (t_max / s_min).max(1.0);
    ratio.is_finite().then_some(ratio)
}

/// The eight crossing prices (the rest of `prices` are the turns').
fn crossing_prices(p: &Params) -> [f32; 8] {
    [
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.through_busy,
        p.through_busy_light,
    ]
}

/// The least and the most a model's street table (its `rules`) can multiply
/// a stretch's priority by, on a stretch whose `class_dials` entry is
/// `index` (`class_dial_index`), whatever its speed, lanes, routes, tunnels
/// or crossings. `protected`: the model rides protected lanes as cycleways,
/// so the cycleway's entry also holds protected lanes on any road. None for
/// a table this doesn't know.
fn street_range(p: &Params, index: usize, protected: bool) -> Option<(f32, f32)> {
    let is = |c: RoadClass| index == c as usize || (index == ALLEY && c == RoadClass::Service);
    let any = |c: &[RoadClass]| c.iter().any(|&c| is(c));
    let r = match p.rules.as_str() {
        // A protected lane is priced as a cycleway, the same as one.
        "safer" => {
            if is(RoadClass::Cycleway) {
                return Some((1.4, 1.4 * 1.6));
            }
            let (lo, hi) = if is(RoadClass::Primary) {
                (0.1, 1.4)
            } else if is(RoadClass::Trunk) {
                (0.1, 0.1)
            } else if is(RoadClass::Secondary) {
                (0.25, 1.4)
            } else if is(RoadClass::Tertiary) {
                (1.3, 1.4)
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                (0.95, 1.4)
            } else if is(RoadClass::Service) {
                (0.35, 0.35)
            } else if any(&[RoadClass::Road, RoadClass::Other]) {
                (1.0, 1.4)
            } else {
                (1.0, 1.0)
            };
            // Fast roads ×0.3; a bike route on a quiet street ×1.6.
            (lo * 0.3, hi * 1.6)
        }
        "gh-direct" | "gh-fun" if protected && is(RoadClass::Cycleway) => {
            // These tables read a protected lane's road, whatever it is.
            let mut range = (f32::INFINITY, 0.0f32);
            for i in 0..CLASS_DIALS {
                let (lo, hi) = street_range(p, i, false)?;
                range = (range.0.min(lo), range.1.max(hi));
            }
            return Some(range);
        }
        "gh-direct" => {
            let (lo, hi) = if is(RoadClass::Service) {
                (0.5, 0.5)
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                (0.85, 0.85)
            } else if is(RoadClass::Tertiary) {
                (1.1, 1.1)
            } else if is(RoadClass::Secondary) {
                (1.4, 1.4)
            } else if is(RoadClass::Primary) {
                (0.6, 1.0)
            } else {
                (1.0, 1.0)
            };
            // Fast roads ×0.5.
            (lo * 0.5, hi)
        }
        // A walking route ×1.5, and spared the secondary and tertiary cuts.
        "gh-fun" => {
            if any(&[RoadClass::Path, RoadClass::Footway]) {
                (2.2, 2.2 * 1.5)
            } else if is(RoadClass::Pedestrian) {
                (2.0, 2.0 * 1.5)
            } else if any(&[RoadClass::Residential, RoadClass::LivingStreet]) {
                (1.8, 1.8 * 1.5)
            } else if is(RoadClass::Cycleway) {
                (1.2, 1.2 * 1.5)
            } else if is(RoadClass::Primary) {
                (0.2, 1.5)
            } else if is(RoadClass::Trunk) {
                (0.2, 0.2 * 1.5)
            } else if is(RoadClass::Secondary) {
                (0.6, 1.5)
            } else if is(RoadClass::Tertiary) {
                (0.8, 1.5)
            } else {
                (1.0, 1.5)
            }
        }
        "direct-walk" => {
            let v = if is(RoadClass::Service) {
                0.6
            } else if any(&[RoadClass::Residential, RoadClass::Unclassified, RoadClass::LivingStreet]) {
                0.9
            } else if is(RoadClass::Tertiary) {
                1.15
            } else if any(&[RoadClass::Secondary, RoadClass::Primary]) {
                1.35
            } else {
                1.0
            };
            (v, v)
        }
        // A walking route, a tunnel and an unmarked crossing multiply in.
        "local-walk" => {
            let v = if any(&[RoadClass::Pedestrian, RoadClass::LivingStreet]) {
                1.4
            } else if is(RoadClass::Path) {
                1.2
            } else if is(RoadClass::Service) {
                0.6
            } else {
                1.0
            };
            (v * 0.6 * 0.4, v * 1.3)
        }
        "explore-walk" => {
            let (lo, hi) = if any(&[RoadClass::Pedestrian, RoadClass::LivingStreet]) {
                (1.8, 1.8)
            } else if is(RoadClass::Path) {
                (1.4, 1.4)
            } else if is(RoadClass::Footway) {
                (1.0, 1.4)
            } else if is(RoadClass::Service) {
                (0.5, 0.5)
            } else {
                (1.0, 1.0)
            };
            (lo * 0.5 * 0.4, hi * 1.6)
        }
        // No table: the mode's own profile alone.
        "none" | "plain" => (1.0, 1.0),
        _ => return None,
    };
    Some(r)
}

/// The most `t`'s street table and road-type preferences together raise a
/// stretch's priority over `s`'s: on one table, the largest ratio of
/// their preferences for one entry (a stretch takes one entry); on two, the
/// most `t`'s table can give a stretch over the least `s`'s can, entry by
/// entry, times the preferences' ratio. None where the two read protected
/// lanes differently, or for a table `street_range` doesn't know.
fn street_rise(s: &Params, t: &Params) -> Option<f32> {
    if s.protected_as_cycleway != t.protected_as_cycleway || s.foot != t.foot {
        return None;
    }
    let protected = s.protected_as_cycleway && !s.foot;
    let mut most = 1.0f32;
    for i in 0..CLASS_DIALS {
        let (a, b) = (s.class_dials[i], t.class_dials[i]);
        if !(a.is_finite() && b.is_finite() && a > 0.0 && b >= 0.0) {
            return None;
        }
        let wide_rise = if !s.foot && i == RoadClass::Tertiary as usize {
            if !(s.wide_tertiary_factor.is_finite() && t.wide_tertiary_factor.is_finite() && s.wide_tertiary_factor > 0.0 && t.wide_tertiary_factor >= 0.0) {
                return None;
            }
            (t.wide_tertiary_factor / s.wide_tertiary_factor).max(1.0)
        } else {
            1.0
        };
        let tables = if s.rules == t.rules {
            wide_rise
        } else {
            let ((lo, _), (_, hi)) = (street_range(s, i, protected)?, street_range(t, i, protected)?);
            (hi / lo) * wide_rise
        };
        most = most.max(tables * b / a);
    }
    Some(most)
}
