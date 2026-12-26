// Bike and foot access, priorities, speeds and tag parsing:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! What a way's tags mean for routing.
//!
//! Two sets of rules live here:
//! - GraphHopper's bike profile (access, oneways, priority, speed), ported
//!   from its 11.1 source (BikeCommonAccessParser, BikeCommonPriorityParser,
//!   BikeCommonAverageSpeedParser). Its quirks are kept on purpose: a
//!   street with no posted speed has no speed (not 0, not 50).
//! - Street classification facts: how busy a street is (`traffic_level`) and
//!   what bike infrastructure it has (`bike_infra_directions`).
//!
//! `way_info` gathers both into what the graph keeps per way.

pub use sidewinder_core::kinds::{
    BUSY, INFRA_BY_DIRECTION, INFRA_NAMES, INFRA_NONE, INFRA_PAINT, INFRA_PATH, INFRA_PROTECTED, INFRA_SHARROW, INFRA_TRACK_HELD, MODERATE, QUIET, RoadClass,
    is_rough, traffic_level,
};

macro_rules! forward_tags {
    ($field:tt) => {
        fn drives_on_left(&self) -> bool {
            self.$field.drives_on_left()
        }
        fn one_way_tracks(&self) -> $crate::tags::TrackHabit {
            self.$field.one_way_tracks()
        }
    };
    ($field:tt, each) => {
        fn each(&self, f: &mut dyn FnMut(&str, &str)) {
            self.$field.each(f);
        }
        forward_tags!($field);
    };
}

mod infra;
mod rules;
mod speeds;
#[cfg(test)]
mod tests;

pub(crate) use infra::{BuildFacility, facility_facts_in, way_sides};
pub use infra::{Sidewalk, bike_infra, bike_infra_directions, is_bike_designated, sidewalks};
pub(crate) use rules::way_flags_in;
pub use rules::{
    Defaults, Rules, TrackHabit, bike_directions, bike_priority, bike_way_access, car_free_flags, foot_access, foot_priority, is_ferry, is_roundabout, lanes,
    max_width_dm, parse_duration, rider_way_in, stored_bike_priority, street_name, traffic_lanes, way_info, way_info_in, way_info_on,
};
pub use speeds::{DefaultSpeeds, bike_speed, default_speed, default_speed_with, load_default_speeds, maxspeed, parse_speed, riding_speed, riding_speed_in};

/// A way's tags, by key: borrowed from the file as it's read, or a
/// `RawWay`'s own copies.
pub trait Tags {
    /// The value of `k`, if the way has it.
    fn tag(&self, k: &str) -> Option<&str>;
    /// Every key and value, for the rules that look for a pattern of keys.
    fn each(&self, f: &mut dyn FnMut(&str, &str));
    /// Whether the way's country drives on the left (`Rules`). A wrapper
    /// passes on what it wraps.
    fn drives_on_left(&self) -> bool {
        false
    }
    /// How an undirected lone track on a one-way street carries bikes.
    fn one_way_tracks(&self) -> TrackHabit {
        TrackHabit::BySide
    }
}

impl Tags for [(&str, &str)] {
    fn tag(&self, k: &str) -> Option<&str> {
        self.iter().find(|(kk, _)| *kk == k).map(|(_, v)| *v)
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        for (k, v) in self {
            f(k, v);
        }
    }
}

pub(super) const INTENDED: &[&str] = &["yes", "designated", "official", "permissive"];
pub(super) const ONEWAYS: &[&str] = &["yes", "true", "1", "-1"];
/// What closes a way to bikes (GraphHopper's restricted values for bikes; private is blocked).
pub(super) const BIKE_RESTRICTED: &[&str] = &[
    "no",
    "restricted",
    "military",
    "emergency",
    "private",
    "permit",
    "agricultural",
    "forestry",
    "delivery",
];
/// What closes a way to walkers.
pub(super) const FOOT_RESTRICTED: &[&str] = &["no", "restricted", "military", "emergency", "private", "permit"];

pub(super) fn has(w: &(impl Tags + ?Sized), k: &str, values: &[&str]) -> bool {
    w.tag(k).is_some_and(|v| values.contains(&v))
}

pub(super) fn is(w: &(impl Tags + ?Sized), k: &str, v: &str) -> bool {
    w.tag(k) == Some(v)
}

/// The most specific restriction tag present decides (GraphHopper's getFirstValue).
pub(crate) fn first_value<'a, W: Tags + ?Sized>(w: &'a W, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| w.tag(k)).map(|v| v.split(';').next().unwrap_or("").trim())
}
