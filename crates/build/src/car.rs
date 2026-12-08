// Restricted access (`ENDS`), living_street/service speeds and barrier
// passability include rules ported from:
// - Project OSRM `profiles/car.lua` (https://github.com/Project-OSRM/osrm-backend),
//   Copyright (c) 2017, Project OSRM contributors, BSD 2-Clause License.
// Modified for Sidewinder: Rust graph/types, ends-only access handling and local fixes.
// See NOTICE and LICENSES/BSD-2-Clause.txt; this is not an unchanged upstream file.

//! Car access, speeds, barriers and stored driving facts.
use crate::tags::{self, Tags};
use sidewinder_core::car::{CAR_ENDS_BWD, CAR_ENDS_FWD, CAR_ENDS_ONLY, CAR_FERRY, CAR_SIGNED, CAR_TOLL, CarWay};

/// Highways a car may use unless their tags close them.
const CAR_HIGHWAYS: &[&str] = &[
    "motorway",
    "motorway_link",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
    "unclassified",
    "residential",
    "living_street",
    "service",
    "road",
];
/// Highways a car may use only where its tags open them to cars.
const CAR_IF_OPENED: &[&str] = &["track", "pedestrian"];

const YES: &[&str] = &["yes", "permissive", "designated", "motorcar", "motor_vehicle", "vehicle", "official"];
/// OSRM's restricted list: at a trip's ends, not through.
const ENDS: &[&str] = &["private", "destination", "delivery", "customers", "residents", "permit", "unknown"];
const KEYS: &[&str] = &["motorcar", "motor_vehicle", "vehicle", "access"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    No,
    EndsOnly,
    Yes,
}

fn value<'a>(w: &'a (impl Tags + ?Sized), keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| w.tag(k)).map(|v| v.split(';').next().unwrap_or("").trim())
}

fn verdict(v: &str) -> Access {
    if YES.contains(&v) {
        Access::Yes
    } else if ENDS.contains(&v) {
        Access::EndsOnly
    } else {
        Access::No
    }
}

/// Whether a car may use the way, and how.
pub fn access(w: &(impl Tags + ?Sized)) -> Access {
    let Some(hw) = w.tag("highway") else {
        // Ferries (`route=ferry`): follow OSM motorcar > motor_vehicle > vehicle > access
        // hierarchy. When no motor/vehicle tag is set, a ferry tagged only for foot or
        // bicycle traffic is treated as non-motorized unless a motor tag allows cars.
        if tags::is_ferry(w) {
            if let Some(v) = value(w, &["motorcar", "motor_vehicle", "vehicle"]) {
                return if verdict(v) == Access::Yes { Access::Yes } else { Access::No };
            }
            if value(w, &["access"]).is_some_and(|v| verdict(v) != Access::Yes) {
                return Access::No;
            }
            let non_motorized = ["foot", "bicycle"]
                .into_iter()
                .any(|k| value(w, &[k]).is_some_and(|v| verdict(v) == Access::Yes));
            return if non_motorized { Access::No } else { Access::Yes };
        }
        return Access::No;
    };
    if w.tag("impassable") == Some("yes") || w.tag("status") == Some("impassable") || w.tag("area") == Some("yes") {
        return Access::No;
    }
    if hw == "service" && w.tag("service") == Some("emergency_access") {
        return Access::No;
    }
    if CAR_IF_OPENED.contains(&hw) {
        // Opened only by a tag for motor vehicles (or `access=yes` on a track).
        let keys: &[&str] = if hw == "track" { KEYS } else { &KEYS[..3] };
        return match value(w, keys).map(verdict) {
            Some(Access::Yes) => Access::Yes,
            _ => Access::No,
        };
    }
    if !CAR_HIGHWAYS.contains(&hw) {
        return Access::No;
    }
    match value(w, KEYS).map(verdict) {
        Some(a) => a,
        None => Access::Yes,
    }
}

/// Whether the build keeps the way for cars where nobody else may use it.
/// Ends-only driveways stay out (2026-10-14: 211,000 in Missouri).
pub fn car_way(w: &(impl Tags + ?Sized)) -> bool {
    // Preserve the existing private-driveway exclusion even when only the
    // bicycle tag says private; retaining it must not create a new arm.
    if w.tag("highway") == Some("service")
        && w.tag("service") == Some("driveway")
        && (w.tag("access") == Some("private") || w.tag("bicycle") == Some("private"))
    {
        return false;
    }
    match access(w) {
        Access::Yes => true,
        Access::EndsOnly => !(w.tag("highway") == Some("service") && w.tag("service") == Some("driveway")),
        Access::No => false,
    }
}

const ONEWAYS: &[&str] = &["yes", "true", "1"];
fn directional(w: &(impl Tags + ?Sized), backward: bool) -> Option<Access> {
    let keys = if backward {
        ["motorcar:backward", "motor_vehicle:backward", "vehicle:backward", "access:backward"]
    } else {
        ["motorcar:forward", "motor_vehicle:forward", "vehicle:forward", "access:forward"]
    };
    value(w, &keys).map(verdict)
}

/// Which ways along the way a car may drive: (forward, backward).
pub fn directions(w: &(impl Tags + ?Sized)) -> (bool, bool) {
    let hw = w.tag("highway").unwrap_or("");
    let oneway = value(w, &["oneway:motorcar", "oneway:motor_vehicle", "oneway:vehicle", "oneway"]);
    let (mut fwd, mut bwd) = match oneway {
        Some(v) if ONEWAYS.contains(&v) => (true, false),
        Some("-1") => (false, true),
        Some("reversible") => (false, false),
        Some("no" | "false" | "0" | "alternating") => (true, true),
        // A roundabout and a motorway are one-way unless tagged otherwise.
        _ if tags::is_roundabout(w) || hw == "motorway" || hw == "motorway_link" => (true, false),
        _ => (true, true),
    };
    if directional(w, false) == Some(Access::No) {
        fwd = false;
    }
    if directional(w, true) == Some(Access::No) {
        bwd = false;
    }
    (fwd, bwd)
}

/// Default free-flow speeds by OSM `highway=*` class (km/h), with OSRM's
/// living_street and service-aisle speeds.
fn class_speed(w: &(impl Tags + ?Sized)) -> f32 {
    match w.tag("highway").unwrap_or("") {
        "motorway" => 110.0,
        "motorway_link" => 65.0,
        "trunk" => 85.0,
        "trunk_link" => 55.0,
        "primary" => 70.0,
        "primary_link" => 50.0,
        "secondary" => 55.0,
        "secondary_link" => 45.0,
        "tertiary" => 45.0,
        "tertiary_link" => 35.0,
        "unclassified" => 35.0,
        "residential" => 30.0,
        "living_street" => 10.0,
        "service" => match w.tag("service") {
            // OSRM halves these (service_penalties); here, as a speed.
            Some("parking_aisle" | "parking" | "alley" | "driveway" | "drive-through" | "drive-thru") => 10.0,
            _ => 20.0,
        },
        "track" => match w.tag("tracktype") {
            Some("grade1") => 20.0,
            Some("grade2") => 15.0,
            _ => 10.0,
        },
        "pedestrian" => 10.0,
        _ => 25.0,
    }
}

/// Free-flow speed caps on unpaved or rough OSM `surface=*` tags (km/h).
fn surface_cap(w: &(impl Tags + ?Sized)) -> Option<f32> {
    Some(match w.tag("surface")? {
        "paving_stones" | "sett" => 50.0,
        "compacted" | "fine_gravel" => 45.0,
        "gravel" | "pebblestone" => 40.0,
        "unpaved" | "cobblestone" | "unhewn_cobblestone" | "dirt" | "earth" | "ground" | "wood" => 30.0,
        "sand" | "grass" | "mud" => 20.0,
        _ => return None,
    })
}

/// The free-flow speed one way along the way, km/h: 90% of the posted
/// limit (an advisory one where it's lower), else the class's default.
pub fn speed(w: &(impl Tags + ?Sized), backward: bool) -> f32 {
    let hw = w.tag("highway").unwrap_or("");
    let advisory = w.tag("maxspeed:advisory").and_then(|v| tags::parse_speed(v, hw));
    let posted = tags::maxspeed(w, backward);
    let limit = match (posted, advisory) {
        (Some(p), Some(a)) => Some(p.min(a)),
        (p, a) => p.or(a),
    };
    let v = limit.map_or_else(|| class_speed(w), |l| (l * 0.9).max(1.0));
    surface_cap(w).map_or(v, |c| v.min(c))
}

/// A way's car facts, or None when a car may not use it.
pub fn facts(w: &(impl Tags + ?Sized)) -> Option<CarWay> {
    let a = access(w);
    if a == Access::No {
        return None;
    }
    let mut flags = 0;
    if a == Access::EndsOnly {
        flags |= CAR_ENDS_ONLY;
    }
    if directional(w, false) == Some(Access::EndsOnly) {
        flags |= CAR_ENDS_FWD;
    }
    if directional(w, true) == Some(Access::EndsOnly) {
        flags |= CAR_ENDS_BWD;
    }
    if w.tag("toll") == Some("yes") {
        flags |= CAR_TOLL;
    }
    if w.tag("destination").is_some() || w.tag("destination:ref").is_some() || w.tag("junction:ref").is_some() {
        flags |= CAR_SIGNED;
    }
    if w.tag("highway").is_none() {
        // A ferry: the cost model takes its speed from its duration.
        return Some(CarWay {
            fwd: 1,
            bwd: 1,
            flags: flags | CAR_FERRY,
            _pad: 0,
        });
    }
    let (f, b) = directions(w);
    let kmh = |back: bool| speed(w, back).round().clamp(1.0, 150.0) as u8;
    let (fwd, bwd) = (if f { kmh(false) } else { 0 }, if b { kmh(true) } else { 0 });
    if fwd == 0 && bwd == 0 {
        return None;
    }
    Some(CarWay { fwd, bwd, flags, _pad: 0 })
}

/// OSRM's car barriers: anything but a gate (passable, private or not:
/// what's behind a private gate is ends-only), a toll booth, a border, a
/// cattle grid and the like, unless the node opens it to motor vehicles.
pub fn blocks_car(barrier: &str, permission: Option<&str>, kerb: &str, bollard: &str) -> bool {
    if barrier.is_empty() {
        return false;
    }
    if let Some(permission) = permission {
        return verdict(permission.split(';').next().unwrap_or("").trim()) == Access::No;
    }
    let passable = matches!(
        barrier,
        "gate"
            | "lift_gate"
            | "swing_gate"
            | "sliding_gate"
            | "toll_booth"
            | "border_control"
            | "cattle_grid"
            | "sally_port"
            | "no"
            | "entrance"
            | "height_restrictor"
            | "arch"
    ) || (barrier == "bollard" && bollard == "rising")
        || (barrier == "kerb" && matches!(kerb, "lowered" | "flush"));
    !passable
}

/// Same duration treatment as rider ferries, with the car's 2..40 km/h range.
pub fn ferry_speed(length: f32, seconds: f32) -> f32 {
    let from_duration = (seconds.is_finite() && seconds > 0.0).then(|| length * 3.6 / seconds).filter(|&v| v >= 0.1);
    let v = match from_duration {
        Some(v) => (v / 1.4).round(),
        None if length < 500.0 => 1.0,
        None => 6.0,
    };
    v.clamp(2.0, 40.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn access_rules() {
        for hw in ["motorway", "motorway_link", "residential"] {
            assert!(car_way(&[("highway", hw)][..]));
        }
        for hw in ["footway", "track", "busway"] {
            assert_eq!(access(&[("highway", hw)][..]), Access::No);
        }
        assert_eq!(access(&[("highway", "track"), ("motor_vehicle", "yes")][..]), Access::Yes);
        assert_eq!(access(&[("highway", "busway"), ("motorcar", "yes")][..]), Access::No);
        assert_eq!(access(&[("highway", "residential"), ("access", "private")][..]), Access::EndsOnly);
        assert!(car_way(&[("highway", "residential"), ("access", "private")][..]));
        assert!(!car_way(&[("highway", "service"), ("service", "driveway"), ("access", "private")][..]));
        assert_eq!(access(&[("highway", "residential"), ("motor_vehicle", "destination")][..]), Access::EndsOnly);
        assert_eq!(access(&[("highway", "residential"), ("access", "no"), ("motorcar", "yes")][..]), Access::Yes);
        for tags in [
            vec![("highway", "service"), ("service", "emergency_access")],
            vec![("highway", "residential"), ("impassable", "yes")],
            vec![("highway", "residential"), ("status", "impassable")],
            vec![("highway", "residential"), ("area", "yes")],
        ] {
            assert!(!car_way(tags.as_slice()));
        }
        assert_eq!(access(&[("route", "ferry")][..]), Access::Yes);
        assert_eq!(access(&[("route", "ferry"), ("foot", "no")][..]), Access::Yes);
        assert_eq!(access(&[("route", "ferry"), ("foot", "yes")][..]), Access::No);
        assert_eq!(access(&[("route", "ferry"), ("bicycle", "designated")][..]), Access::No);
        assert_eq!(access(&[("route", "ferry"), ("foot", "yes"), ("motorcar", "yes")][..]), Access::Yes);
        assert_eq!(access(&[("route", "ferry"), ("motor_vehicle", "no")][..]), Access::No);
        assert_eq!(access(&[("route", "ferry"), ("access", "private")][..]), Access::No);
    }
}

#[cfg(test)]
mod stored_tests {
    use super::*;
    #[test]
    fn directional_access_uses_the_undirected_verdict() {
        for (direction, bit) in [("forward", 16), ("backward", 32)] {
            for key in ["motorcar", "motor_vehicle", "vehicle", "access"] {
                let key = format!("{key}:{direction}");
                for v in ["private", "destination", "delivery", "customers", "residents", "permit", "unknown"] {
                    let c = facts(&[("highway", "residential"), (key.as_str(), v)][..]).unwrap();
                    assert_eq!((c.fwd, c.bwd), (30, 30), "{key}={v}");
                    assert_eq!(c.flags & bit, bit, "{key}={v}");
                }
                for v in ["no", "agricultural", "forestry", "emergency", "psv", "bus"] {
                    let c = facts(&[("highway", "residential"), (key.as_str(), v)][..]).unwrap();
                    assert_eq!(if direction == "forward" { c.fwd } else { c.bwd }, 0, "{key}={v}");
                }
            }
        }
    }
    #[test]
    fn directions_limits_and_signs() {
        let f = |t: &[(&str, &str)]| facts(t).unwrap();
        assert_eq!(
            (f(&[("highway", "motorway"), ("maxspeed", "300")]).fwd, f(&[("highway", "motorway")]).bwd),
            (135, 0) // shared posted-limit parser caps 300 at 150 before the 90% factor
        );
        let c = f(&[
            ("highway", "residential"),
            ("oneway", "yes"),
            ("oneway:bicycle", "no"),
            ("motor_vehicle:forward", "no"),
            ("oneway:motor_vehicle", "no"),
            ("maxspeed:backward", "40"),
            ("maxspeed:advisory", "30"),
        ]);
        assert_eq!((c.fwd, c.bwd), (0, 27));
        assert_eq!(f(&[("highway", "residential"), ("junction:ref", "7")]).flags & CAR_SIGNED, CAR_SIGNED);
        assert_eq!(f(&[("highway", "living_street")]).fwd, 10);
        assert_eq!(f(&[("highway", "primary"), ("surface", "gravel")]).fwd, 40);
        assert_eq!((ferry_speed(10000., 600.), ferry_speed(100., 0.)), (40., 2.));
    }
}
