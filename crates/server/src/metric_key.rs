//! A model's key in a map's metric caches (`Map::metric`, `profiles::Lru`):
//! every parameter that goes into the model's JSON, compared exactly, so a
//! request finds its metric without writing its parameters out.
//!
//! Numbers compare by their bits, so two keys equal here are equal as JSON
//! too; `custom` is never in the model's JSON, so never in a key.

use sidewinder_core::cost::{CLASS_DIALS, Params};
use sidewinder_core::graph::CHAR_CHANNELS;
use std::borrow::Borrow;
use std::hash::{Hash, Hasher};

/// The scalar parameters, in `Params`' order.
const SCALARS: usize = 64;

/// Borrowed view of `Params::custom_char` compared by exact f32 bit patterns,
/// keeping cache lookups zero-allocation.
struct CustomChar<'a>(&'a [(String, f32)]);

impl PartialEq for CustomChar<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(other.0.iter())
                .all(|((na, va), (nb, vb))| na == nb && va.to_bits() == vb.to_bits())
    }
}

impl Eq for CustomChar<'_> {}

impl Hash for CustomChar<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for (name, val) in self.0 {
            name.hash(state);
            val.to_bits().hash(state);
        }
    }
}

/// A model's parameters as compared: borrowed, so a lookup copies nothing.
#[derive(Hash, PartialEq, Eq)]
pub(crate) struct View<'a> {
    scalars: [u32; SCALARS],
    class_dials: [u32; CLASS_DIALS],
    char_factors: [u32; CHAR_CHANNELS],
    custom_char: CustomChar<'a>,
    char_tod_weights: Option<[u32; 4]>,
    rules: &'a str,
    hills: &'a str,
}

impl View<'_> {
    pub(crate) fn of(p: &Params) -> View<'_> {
        // No `..`: a parameter added to the model has to be added here.
        let Params {
            rules,
            car_motorway_extra,
            car_trunk_extra,
            car_turn_extra,
            car_turn_per_km,
            car_turn_max,
            car_bend_extra,
            car_toll_priority,
            car_ferry_priority,
            new_rider,
            alleycat,
            alleycat_wrong_way,
            alleycat_footway,
            alleycat_alley,
            alleycat_private,
            alleycat_pedestrian,
            new_rider_secondary,
            cargo,
            prefer_alleys,
            alley_factor,
            hills,
            hills_strength,
            foot,
            sides,
            absent_side_factor,
            step_free,
            walk_slopes,
            distance_influence,
            turns,
            right,
            left,
            sharp_extra,
            u_turn,
            left_across_busy,
            left_across_busy_light,
            enter_busy,
            cross_busy,
            cross_busy_light,
            cross_moderate,
            through_busy,
            through_busy_light,
            bike_crossings,
            crossing_signal_radius,
            cross_stop_all_factor,
            cross_stop_approach_factor,
            long_leg_m,
            long_leg_weight,
            tile_leg_weight,
            detour_cap,
            detour_extra_m,
            busy_factor,
            busy_grade,
            moderate_factor,
            protected_as_cycleway,
            footway_factor,
            park_factor,
            vibrant_factor,
            beside_busy_factor,
            vibrant_busy_factor,
            sight_factor,
            places_vibrant,
            class_dials,
            fast_road_factor,
            wide_tertiary_factor,
            sidewalk_factor,
            quiet_unmarked_crossings,
            char_factors,
            char_max_boost,
            custom_char,
            char_tod_weights,
            custom: _,
        } = p;
        let (f, b) = (|x: &f32| x.to_bits(), |x: &bool| u32::from(*x));
        View {
            scalars: [
                f(car_motorway_extra),
                f(car_trunk_extra),
                f(car_turn_extra),
                f(car_turn_per_km),
                f(car_turn_max),
                f(car_bend_extra),
                f(car_toll_priority),
                f(car_ferry_priority),
                b(new_rider),
                b(alleycat),
                f(alleycat_wrong_way),
                f(alleycat_footway),
                f(alleycat_alley),
                f(alleycat_private),
                f(alleycat_pedestrian),
                f(new_rider_secondary),
                b(cargo),
                b(prefer_alleys),
                f(alley_factor),
                f(hills_strength),
                b(foot),
                b(sides),
                f(absent_side_factor),
                b(step_free),
                b(walk_slopes),
                f(distance_influence),
                b(turns),
                f(right),
                f(left),
                f(sharp_extra),
                f(u_turn),
                f(left_across_busy),
                f(left_across_busy_light),
                f(enter_busy),
                f(cross_busy),
                f(cross_busy_light),
                f(cross_moderate),
                f(through_busy),
                f(through_busy_light),
                b(bike_crossings),
                f(crossing_signal_radius),
                f(cross_stop_all_factor),
                f(cross_stop_approach_factor),
                f(long_leg_m),
                f(long_leg_weight),
                f(tile_leg_weight),
                f(detour_cap),
                f(detour_extra_m),
                f(busy_factor),
                f(busy_grade),
                f(moderate_factor),
                b(protected_as_cycleway),
                f(footway_factor),
                f(park_factor),
                f(vibrant_factor),
                f(beside_busy_factor),
                f(vibrant_busy_factor),
                f(sight_factor),
                b(places_vibrant),
                f(fast_road_factor),
                f(wide_tertiary_factor),
                f(sidewalk_factor),
                b(quiet_unmarked_crossings),
                f(char_max_boost),
            ],
            class_dials: class_dials.map(|x| x.to_bits()),
            char_factors: char_factors.map(|x| x.to_bits()),
            custom_char: CustomChar(custom_char.as_slice()),
            char_tod_weights: char_tod_weights.map(|tw| tw.map(f32::to_bits)),
            rules,
            hills,
        }
    }
}

/// What a cache can be asked with: its own keys, or a request's parameters.
pub(crate) trait Keyed {
    fn view(&self) -> View<'_>;
}

impl Keyed for Params {
    fn view(&self) -> View<'_> {
        View::of(self)
    }
}

impl Hash for dyn Keyed + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.view().hash(state);
    }
}

impl PartialEq for dyn Keyed + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

impl Eq for dyn Keyed + '_ {}

/// A kept model's key: its parameters, owned.
#[derive(Clone)]
pub(crate) struct Key(Params);

impl Key {
    pub(crate) fn of(p: &Params) -> Key {
        Key(p.clone())
    }
}

impl Keyed for Key {
    fn view(&self) -> View<'_> {
        View::of(&self.0)
    }
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.view().hash(state);
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

impl Eq for Key {}

impl<'a> Borrow<dyn Keyed + 'a> for Key {
    fn borrow(&self) -> &(dyn Keyed + 'a) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(p: &Params) -> String {
        serde_json::to_string(p).unwrap()
    }

    #[test]
    fn keys_agree_with_the_models_json() {
        let names = [
            "safer",
            "direct",
            "explore",
            "scofflaw",
            "walk-chill",
            "walk-direct",
            "walk-explore",
            "car",
            "car-no-highways",
            "car-fewer-turns",
            "car-blank",
        ];
        let models: Vec<Params> = names.iter().map(|n| Params::builtin(n, None).unwrap()).collect();
        for a in &models {
            for b in &models {
                assert_eq!(View::of(a) == View::of(b), json(a) == json(b));
            }
        }
        // Each parameter on its own changes the key, as it changes the JSON.
        let base = Params::default();
        let mut changed = base.clone();
        changed.class_dials[3] = 1.5;
        assert!(View::of(&base) != View::of(&changed));
        let mut changed = base.clone();
        changed.hills = "avoid".into();
        assert!(View::of(&base) != View::of(&changed));
        let mut changed = base.clone();
        changed.quiet_unmarked_crossings = true;
        assert!(View::of(&base) != View::of(&changed));
        let mut changed = base.clone();
        changed.car_toll_priority = 0.05;
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        let mut changed = base.clone();
        changed.car_ferry_priority = 0.05;
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        let mut changed = base.clone();
        changed.char_factors[2] = 2.0;
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        let mut changed = base.clone();
        changed.char_max_boost = 4.0;
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        let mut changed = base.clone();
        changed.custom_char = vec![("street_art".into(), 2.0)];
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        let mut changed = base.clone();
        changed.char_tod_weights = Some([0.0, 0.0, 0.15, 0.85]);
        assert!(View::of(&base) != View::of(&changed));
        assert_ne!(json(&base), json(&changed));
        // `custom` isn't in the JSON, so it isn't in the key.
        let mut custom = base.clone();
        custom.custom = true;
        assert!(View::of(&base) == View::of(&custom));
        assert_eq!(json(&base), json(&custom));
    }

    #[test]
    fn a_request_finds_its_kept_key() {
        let mut kept = std::collections::HashMap::new();
        let safer = Params::builtin("safer", None).unwrap();
        kept.insert(Key::of(&safer), 1);
        assert_eq!(kept.get(&safer as &dyn Keyed), Some(&1));
        assert_eq!(kept.get(&Params::builtin("direct", None).unwrap() as &dyn Keyed), None);
    }
}
