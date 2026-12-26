use super::infra::{Side, WithoutTracks, serves, track_directions, track_held};
use super::rules::{AVOID, BAD, Implied, PREFER, REACH_DESTINATION, SLIGHT_AVOID, UNCHANGED, VERY_BAD, metres};
use super::speeds::OpenBike;
use super::*;
use crate::osm::RawWay;
use sidewinder_core::graph::{
    FOOT_BWD, FOOT_FWD, NO_WIDTH, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_FERRY, W_FOOT, W3_ALLEY, W3_CLOSED, W3_FOOTWAY, W3_LEFT_HAND, W3_PEDESTRIAN, W3_PRIVATE,
    W3_WRONG_BWD, W3_WRONG_FWD, WayInfo,
};

fn way(tags: &[(&str, &str)]) -> RawWay {
    RawWay {
        id: 1,
        nodes: vec![1, 2],
        tags: tags.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

// These inputs need different rider permissions. The way as kept
// stays closed to riders; the rider facts beside it (`rider_way_in`) tell them apart.
#[test]
fn private_street_access_provenance_is_in_the_rider_facts_not_the_way() {
    let resident = way(&[("highway", "residential"), ("access", "private")]);
    let forbidden = way(&[("highway", "residential"), ("access", "private"), ("bicycle", "no"), ("foot", "no")]);
    let a = way_info(&resident, 1, &mut |_| 0).unwrap().0;
    let b = way_info(&forbidden, 1, &mut |_| 0).unwrap().0;
    assert_eq!(bytemuck::bytes_of(&a), bytemuck::bytes_of(&b));
    assert_eq!(crate::car::facts(&resident), crate::car::facts(&forbidden));
    assert!(a.has3(W3_CLOSED));
    assert!(!a.has(W_BIKE | W_FOOT));
    let date = crate::conditional::Date::today();
    let r = rider_way_in(&resident, 1, date, Rules::default(), &a).unwrap();
    assert_eq!(r.modes, sidewinder_core::rider_ends::RIDER_BIKE | sidewinder_core::rider_ends::RIDER_FOOT);
    assert_eq!(r.flags, W_BIKE | W_BIKE_FWD | W_BIKE_BWD | W_FOOT);
    assert_eq!(r.foot, FOOT_FWD | FOOT_BWD);
    assert!(r.bike_priority > 0.0 && r.foot_priority > 0);
    assert_eq!(r.flags3, W3_PRIVATE);
    assert!(rider_way_in(&forbidden, 1, date, Rules::default(), &b).is_none());
}

#[test]
fn only_a_streets_private_access_is_lifted_for_riders() {
    use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT};
    let date = crate::conditional::Date::from_unix(1_792_381_175).unwrap();
    let modes = |t: &[(&str, &str)]| {
        let w = way(t);
        let (info, _) = way_info_on(&w, 1, date, &mut |_| 0)?;
        rider_way_in(&w, 1, date, Rules::default(), &info).map(|r| r.modes)
    };
    let street = [("highway", "residential"), ("access", "private")];
    assert_eq!(modes(&street), Some(RIDER_BIKE | RIDER_FOOT));
    // bicycle=no or foot=no keeps the street closed to that mode.
    assert_eq!(modes(&[street[0], street[1], ("bicycle", "no")]), Some(RIDER_FOOT));
    assert_eq!(modes(&[street[0], street[1], ("foot", "no")]), Some(RIDER_BIKE));
    assert_eq!(modes(&[street[0], ("bicycle", "private")]), Some(RIDER_BIKE), "foot was open");
    assert_eq!(modes(&[street[0], ("access", "private"), ("foot", "yes")]), Some(RIDER_BIKE));
    assert_eq!(
        modes(&[("highway", "unclassified"), ("access", "private"), ("oneway", "yes")]),
        Some(RIDER_BIKE | RIDER_FOOT)
    );
    // Open to riders already, and left exactly so.
    for v in ["destination", "customers", "residents"] {
        assert_eq!(modes(&[street[0], ("access", v)]), None, "{v}");
    }
    // Service roads keep their scofflaw behavior, driveways and tracks out; access=no stays closed.
    assert_eq!(modes(&[("highway", "service"), ("access", "private")]), None);
    assert_eq!(modes(&[("highway", "service"), ("service", "driveway"), ("access", "private")]), None);
    assert_eq!(modes(&[("highway", "track"), ("access", "private"), ("motor_vehicle", "yes")]), None);
    assert_eq!(modes(&[street[0], ("access", "no")]), None);
    // A dated closure in force stays closed, by bike and on foot.
    let closed = [street[0], street[1], ("access:conditional", "no @ (2026 Oct 01-2026 Dec 31)")];
    assert_eq!(modes(&closed), None);
    let lifted = [street[0], street[1], ("access:conditional", "no @ (2025 Oct 01-2025 Dec 31)")];
    assert_eq!(modes(&lifted), Some(RIDER_BIKE | RIDER_FOOT), "a closure past doesn't apply");
}

#[test]
fn alleycat_keeps_only_its_extra_ways() {
    let info = |t: &[(&str, &str)]| way_info(&way(t), 1, &mut |_| 0).map(|x| x.0);
    assert_eq!(size_of::<WayInfo>(), 56);
    for key in ["access", "bicycle"] {
        let private = info(&[("highway", "service"), (key, "private"), ("foot", "no")]).unwrap();
        assert!(private.has3(W3_PRIVATE));
        assert!(!private.has(W_BIKE | W_FOOT));
        assert_eq!(private.foot, 0);
        assert!(private.bike_priority > 0.0);
        assert!(info(&[("highway", "service"), ("service", "driveway"), (key, "private"), ("foot", "no")]).is_none());
    }
    for (tags, flag) in [
        (vec![("highway", "service"), ("service", "alley")], W3_ALLEY),
        (vec![("highway", "footway"), ("bicycle", "no")], W3_FOOTWAY),
        (vec![("highway", "path"), ("bicycle", "dismount")], W3_FOOTWAY),
        (vec![("highway", "pedestrian")], W3_PEDESTRIAN),
        (vec![("highway", "residential"), ("oneway", "-1")], W3_WRONG_FWD),
        (vec![("highway", "residential"), ("oneway", "yes")], W3_WRONG_BWD),
    ] {
        assert!(info(&tags).unwrap().has3(flag), "{tags:?}");
    }
    for tags in [
        vec![("highway", "footway"), ("access", "no"), ("foot", "yes")],
        vec![("highway", "path"), ("access", "private"), ("foot", "yes")],
        vec![("highway", "service"), ("service", "driveway")],
        vec![("highway", "motorway"), ("bicycle", "yes")],
    ] {
        assert!(info(&tags).unwrap().has3(W3_CLOSED), "{tags:?}");
    }
    assert!(info(&[("highway", "footway"), ("bicycle", "no"), ("foot", "no")]).is_none());
    assert!(!info(&[("highway", "footway"), ("bicycle", "yes")]).unwrap().has3(W3_FOOTWAY));
    assert!(!info(&[("highway", "steps")]).unwrap().has3(W3_FOOTWAY));
    assert!(
        !info(&[("highway", "path"), ("access", "private"), ("bicycle", "yes")]).unwrap().has3(W3_CLOSED),
        "explicit bike permission stays open, as in Direct"
    );
    assert!(
        info(&[("highway", "cycleway"), ("cycleway", "sidewalk"), ("bicycle", "no")])
            .unwrap()
            .has3(W3_FOOTWAY)
    );
}

#[test]
fn alleycat_rides_at_the_open_roads_speed() {
    for hw in ["footway", "path", "pedestrian", "service", "residential"] {
        let t = way(&[
            ("highway", hw),
            ("bicycle", "dismount"),
            ("surface", "gravel"),
            ("smoothness", "bad"),
            ("maxspeed:backward", "5"),
        ]);
        let open = way(&[
            ("highway", hw),
            ("bicycle", "yes"),
            ("surface", "gravel"),
            ("smoothness", "bad"),
            ("maxspeed:backward", "5"),
        ]);
        assert_eq!(bike_speed(&t, false), (4.0, 4.0));
        for network in [false, true] {
            assert_eq!(riding_speed(&t, network), bike_speed(&open, network));
        }
    }
    assert_eq!(riding_speed(&way(&[("highway", "footway")]), false), (12.0, 12.0));
    assert_eq!(riding_speed(&way(&[("highway", "service"), ("access", "private")]), false), (18.0, 18.0));
}

#[test]
fn a_nameless_bridge_takes_its_bridge_name() {
    let bridge = [("highway", "cycleway"), ("bridge", "yes"), ("bridge:name", "Gordie Howe International Bridge")];
    assert_eq!(street_name(&way(&bridge)), "Gordie Howe International Bridge");
    assert_eq!(
        street_name(&way(&[("name", "Jefferson Avenue"), ("bridge:name", "Some Bridge")])),
        "Jefferson Avenue"
    );
    assert_eq!(street_name(&way(&[("name", " "), ("bridge:name", "Some Bridge")])), "Some Bridge");
    assert_eq!(street_name(&way(&[("highway", "footway")])), "");
}

#[test]
fn foot_access_like_graphhopper() {
    let acc = |tags: &[(&str, &str)]| foot_access(&way(tags));
    assert_eq!(acc(&[("highway", "footway")]), Some((true, true)));
    assert_eq!(acc(&[("highway", "trunk")]), Some((true, true)), "allowed, though at the lowest priority");
    assert_eq!(acc(&[("highway", "motorway")]), None);
    assert_eq!(
        acc(&[("highway", "motorway"), ("sidewalk", "right")]),
        Some((true, true)),
        "a sidewalk opens it"
    );
    assert_eq!(acc(&[("highway", "corridor")]), None);
    assert_eq!(acc(&[("highway", "corridor"), ("foot", "yes")]), Some((true, true)), "an allowing tag wins");
    assert_eq!(acc(&[("highway", "residential"), ("access", "private")]), None);
    assert_eq!(acc(&[("highway", "residential"), ("access", "private"), ("foot", "yes")]), Some((true, true)));
    assert_eq!(
        acc(&[("highway", "footway"), ("foot", "no;yes")]),
        Some((true, true)),
        "any allowing value wins"
    );
    assert_eq!(acc(&[("highway", "steps"), ("oneway", "yes")]), Some((true, false)));
    assert_eq!(
        acc(&[("highway", "residential"), ("oneway", "yes")]),
        Some((true, true)),
        "oneway is for vehicles"
    );
    assert_eq!(acc(&[("highway", "footway"), ("oneway:foot", "-1")]), Some((false, true)));
    // Sidewinder, not GraphHopper: a footway's oneway is for its walkers.
    assert_eq!(acc(&[("highway", "footway"), ("oneway", "yes")]), Some((true, false)));
    assert_eq!(acc(&[("highway", "footway"), ("oneway", "-1")]), Some((false, true)));
    assert_eq!(acc(&[("highway", "steps"), ("oneway", "-1")]), Some((false, true)));
    assert_eq!(acc(&[("highway", "footway"), ("oneway", "yes"), ("oneway:foot", "no")]), Some((true, true)));
    assert_eq!(
        acc(&[("highway", "path"), ("oneway", "yes")]),
        Some((true, true)),
        "a path's oneway is often a mountain bike's"
    );
    assert_eq!(
        acc(&[("highway", "pedestrian"), ("oneway", "yes")]),
        Some((true, true)),
        "a pedestrian street's is its deliveries'"
    );
    assert_eq!(acc(&[("highway", "cycleway"), ("oneway", "yes")]), Some((true, true)));
    assert_eq!(acc(&[("highway", "residential"), ("motorroad", "yes")]), None);
    assert_eq!(acc(&[("highway", "via_ferrata")]), None);
}

/// Freeze plain sidewalk values alongside side-qualified tags.
#[test]
fn plain_sidewalk_access_and_priority_are_unchanged() {
    // (tags, priority with yes/unknown, priority with no/none/separate)
    type Context<'a> = (&'a [(&'a str, &'a str)], i32, i32);
    let contexts: &[Context<'_>] = &[
        (&[("highway", "primary")], AVOID, BAD),
        (&[("highway", "secondary")], AVOID, BAD),
        (&[("highway", "trunk")], BAD, REACH_DESTINATION),
        (&[("highway", "tertiary")], UNCHANGED, AVOID),
        (&[("highway", "unclassified")], UNCHANGED, AVOID),
        (&[("highway", "unclassified"), ("maxspeed", "80")], AVOID, BAD),
        (&[("highway", "primary"), ("maxspeed", "15")], PREFER, PREFER),
        (&[("highway", "residential")], PREFER, PREFER),
        (&[("highway", "residential"), ("tunnel", "yes")], UNCHANGED, AVOID),
        (&[("highway", "primary"), ("foot", "designated")], PREFER, PREFER),
        (&[("highway", "primary"), ("foot", "use_sidepath")], VERY_BAD, VERY_BAD),
        (&[("highway", "primary"), ("bicycle", "designated")], SLIGHT_AVOID, SLIGHT_AVOID),
    ];
    for value in [
        None,
        Some("yes"),
        Some("both"),
        Some("left"),
        Some("right"),
        Some("no"),
        Some("none"),
        Some("separate"),
        Some("unknown"),
        Some(""),
    ] {
        for &(context, ordinary, missing) in contexts {
            let mut tags = context.to_vec();
            if let Some(v) = value {
                tags.push(("sidewalk", v));
            }
            let expected = if matches!(value, Some("no" | "none" | "separate")) {
                missing
            } else {
                ordinary
            };
            assert_eq!(foot_priority(&way(&tags)), expected as u8, "{tags:?}");
        }
        for highway in ["motorway", "corridor", "via_ferrata", "primary", "residential"] {
            for permission in [None, Some("no"), Some("yes")] {
                let mut tags = vec![("highway", highway)];
                if let Some(v) = value {
                    tags.push(("sidewalk", v));
                }
                if let Some(v) = permission {
                    tags.push(("foot", v));
                }
                let allowed = highway != "via_ferrata"
                    && permission.map_or_else(
                        || matches!(highway, "primary" | "residential") || matches!(value, Some("yes" | "both" | "left" | "right")),
                        |v| v == "yes",
                    );
                assert_eq!(foot_access(&way(&tags)), allowed.then_some((true, true)), "{tags:?}");
            }
        }
    }
}

#[test]
fn sidewalks_resolve_each_side_before_both_and_plain() {
    let cases: &[(&[(&str, &str)], &str)] = &[
        (&[("sidewalk:both", "yes")], "yes"),
        (&[("sidewalk:both", "no")], "no"),
        (&[("sidewalk:both", "none")], "none"),
        (&[("sidewalk:both", "separate")], "separate"),
        (&[("sidewalk:left", "yes")], "left"),
        (&[("sidewalk:right", "yes")], "right"),
        (&[("sidewalk:right", "separate")], "separate"),
        (&[("sidewalk:left", "no")], "no"),
        (&[("sidewalk:left", "separate"), ("sidewalk:right", "yes")], "right"),
        (&[("sidewalk:left", "no"), ("sidewalk:right", "yes")], "right"),
        (&[("sidewalk", "no"), ("sidewalk:both", "yes")], "both"),
        (&[("sidewalk", "both"), ("sidewalk:both", "separate")], "separate"),
        (&[("sidewalk:both", "no"), ("sidewalk:right", "yes")], "right"),
        (&[("sidewalk:both", "yes"), ("sidewalk:left", "no"), ("sidewalk:right", "separate")], "no"),
        (&[("sidewalk", "right"), ("sidewalk:right", "no")], "no"),
        (&[("sidewalk", "left"), ("sidewalk:right", "no")], "left"),
        (&[("sidewalk", "no"), ("sidewalk:both", "unknown")], "unknown"),
    ];
    for &(sides, plain) in cases {
        for highway in ["primary", "trunk", "unclassified", "residential", "motorway"] {
            let mut tags = vec![("highway", highway), ("tunnel", "yes")];
            tags.extend_from_slice(sides);
            let equivalent = way(&[("highway", highway), ("tunnel", "yes"), ("sidewalk", plain)]);
            assert_eq!(foot_priority(&way(&tags)), foot_priority(&equivalent), "priority: {tags:?}");
            assert_eq!(foot_access(&way(&tags)), foot_access(&equivalent), "access: {tags:?}");
            tags.push(("foot", "no"));
            assert_eq!(foot_access(&way(&tags)), None, "sidewalks do not override foot=no");
        }
    }
}

#[test]
fn foot_priority_like_graphhopper() {
    let pr = |tags: &[(&str, &str)]| foot_priority(&way(tags));
    assert_eq!(pr(&[("highway", "footway")]), PREFER as u8);
    assert_eq!(pr(&[("highway", "residential")]), PREFER as u8);
    assert_eq!(pr(&[("highway", "primary")]), AVOID as u8, "BAD, twice better for having sidewalks");
    assert_eq!(pr(&[("highway", "primary"), ("sidewalk", "no")]), BAD as u8);
    assert_eq!(pr(&[("highway", "trunk")]), BAD as u8);
    assert_eq!(pr(&[("highway", "trunk"), ("sidewalk", "separate")]), REACH_DESTINATION as u8);
    assert_eq!(pr(&[("highway", "tertiary")]), UNCHANGED as u8);
    assert_eq!(pr(&[("highway", "unclassified")]), UNCHANGED as u8);
    assert_eq!(pr(&[("highway", "unclassified"), ("maxspeed", "15")]), PREFER as u8);
    assert_eq!(pr(&[("highway", "unclassified"), ("maxspeed", "55 mph")]), AVOID as u8);
    assert_eq!(pr(&[("highway", "unclassified"), ("sidewalk", "none")]), AVOID as u8);
    assert_eq!(pr(&[("highway", "footway"), ("tunnel", "yes")]), UNCHANGED as u8);
    assert_eq!(pr(&[("highway", "footway"), ("bicycle", "designated")]), SLIGHT_AVOID as u8);
    assert_eq!(pr(&[("highway", "path"), ("bicycle", "designated"), ("foot", "designated")]), PREFER as u8);
    assert_eq!(pr(&[("highway", "secondary"), ("foot", "use_sidepath")]), VERY_BAD as u8);
}

#[test]
fn ferries_like_graphhopper() {
    let info = |tags: &[(&str, &str)]| way_info(&way(tags), 1, &mut |_| 0).map(|(w, _)| w);
    let ferry = info(&[("route", "ferry"), ("name", "Coronado Ferry"), ("duration", "00:15")]).unwrap();
    assert!(ferry.has(W_FERRY) && ferry.has(W_BIKE) && ferry.has(W_FOOT));
    assert_eq!(ferry.bike_speed_fwd, 900.0, "its duration, for the speed");
    assert_eq!(ferry.bike_priority, 0.9, "SLIGHT_AVOID for bikes");
    let walkers_only = info(&[("route", "ferry"), ("foot", "yes")]).unwrap();
    assert!(
        !walkers_only.has(W_BIKE) && walkers_only.has(W_FOOT),
        "a foot tag without a bicycle one keeps bikes off"
    );
    // The most specific key decides.
    assert!(info(&[("route", "ferry"), ("access", "no")]).is_none());
    assert!(info(&[("route", "ferry"), ("bicycle", "yes"), ("access", "no")]).unwrap().has(W_BIKE));
    let star_ferry = info(&[
        ("route", "ferry"),
        ("bicycle", "yes"),
        ("foot", "yes"),
        ("vehicle", "no"),
        ("motor_vehicle", "no"),
    ])
    .unwrap();
    assert!(star_ferry.has(W_BIKE) && star_ferry.has(W_FOOT), "bicycle=yes over vehicle=no");
    let no_bikes = info(&[("route", "ferry"), ("vehicle", "no")]).unwrap();
    assert!(!no_bikes.has(W_BIKE) && no_bikes.has(W_FOOT));
    assert!(info(&[("route", "ferry"), ("foot", "yes"), ("access", "no")]).unwrap().has(W_FOOT));
    assert!(info(&[("route", "ferry"), ("ferry", "no")]).is_none());
    assert!(info(&[("route", "bus")]).is_none());
    assert!(info(&[("route", "ferry"), ("duration", "nonsense")]).unwrap().bike_speed_fwd.is_nan());
}

#[test]
fn durations_like_graphhopper() {
    assert_eq!(parse_duration("45"), Some(2700));
    assert_eq!(parse_duration("1:30"), Some(5400));
    assert_eq!(parse_duration("00:15:00"), Some(900));
    assert_eq!(parse_duration("00:20:30"), Some(1230));
    assert_eq!(parse_duration("PT1H30M"), Some(5400));
    assert_eq!(parse_duration("PT20M"), Some(1200));
    assert_eq!(parse_duration("P1DT1H"), Some(90000));
    assert_eq!(parse_duration("soon"), None);
    // Overflowing or malformed durations return None cleanly instead of wrapping or panicking.
    assert_eq!(parse_duration("99999999:00:00"), None);
    assert_eq!(parse_duration("100000000:00"), None);
    assert_eq!(parse_duration("PT99999999H"), None);
    assert_eq!(parse_duration("P999999D"), None);
    assert_eq!(parse_duration("P-1D"), None);
    assert_eq!(parse_duration("4294967295"), None);
    assert_eq!(parse_duration("1193046:28:15"), Some(u32::MAX));
    assert_eq!(parse_duration("1193046:28:16"), None);
    assert_eq!(parse_duration("1193046:29:00"), None);
}

#[test]
fn widths_like_graphhopper() {
    let wd = |tags: &[(&str, &str)]| max_width_dm(&way(tags));
    assert_eq!(wd(&[("width", "1.5")]), 15);
    assert_eq!(wd(&[("maxwidth", "2 m"), ("width", "5")]), 20, "maxwidth first");
    assert_eq!(wd(&[("maxwidth", "6'6\"")]), 20);
    assert_eq!(wd(&[("width", "250 cm")]), 25);
    assert_eq!(wd(&[("width", "~2")]), 16);
    assert_eq!(wd(&[("width", "3 ft")]), 9);
    assert_eq!(wd(&[("width", "15")]), NO_WIDTH, "12.7 m and up reads as infinite");
    assert_eq!(wd(&[("width", "1,5")]), NO_WIDTH, "no decimal commas");
    assert_eq!(wd(&[("width", "narrow")]), NO_WIDTH);
    assert_eq!(wd(&[]), NO_WIDTH);
}

#[test]
fn metres_covers_units_approximations_invalid_and_long_inputs() {
    assert!((metres("8' 6\"").unwrap() - 2.5908).abs() < 1e-6);
    assert!((metres("8'6''").unwrap() - 2.5908).abs() < 1e-6);
    assert!((metres("6in").unwrap() - 0.1524).abs() < 1e-6);
    assert!((metres("6 in").unwrap() - 0.1524).abs() < 1e-6);
    assert!((metres("2.5 meters").unwrap() - 2.5).abs() < 1e-6);
    assert!((metres("2.5 mt.").unwrap() - 2.5).abs() < 1e-6);
    assert!((metres("2.5 mtrs").unwrap() - 2.5).abs() < 1e-6);
    assert!((metres("10 feet").unwrap() - 3.048).abs() < 1e-6);
    assert!((metres("approx 3 m").unwrap() - 2.4).abs() < 1e-6);
    assert!((metres("2\u{00a0}m").unwrap() - 2.0).abs() < 1e-6);
    assert_eq!(metres("〜2"), None);
    assert_eq!(metres("default"), None);
    assert_eq!(metres("unknown"), None);
    assert_eq!(metres("unrestricted"), None);
    assert_eq!(metres("2;3"), None);
    // Overflow past the 128-byte stack buffer falls back to heap identically.
    let long = format!("{}2.5{}", "'".repeat(80), " ");
    assert_eq!(metres(&long), None);
    let long_valid = format!("{}2.5 m", " ".repeat(200));
    assert!((metres(&long_valid).unwrap() - 2.5).abs() < 1e-6);
    let long_quotes = format!("{}\"2\"", "\"".repeat(70));
    assert_eq!(metres(&long_quotes), None);
}

#[test]
fn speeds_parse_like_graphhopper() {
    assert!((parse_speed("25 mph", "residential").unwrap() - 40.234).abs() < 0.01);
    assert_eq!(parse_speed("50", "residential"), Some(50.0));
    assert_eq!(parse_speed("none", "residential"), None, "none only counts on fast roads");
    assert_eq!(parse_speed("none", "motorway"), Some(150.0));
    assert_eq!(parse_speed("walk", "living_street"), Some(6.0));
    assert_eq!(parse_speed("signals", "primary"), None);
    assert_eq!(parse_speed("30;40", "secondary"), Some(30.0));
}

#[test]
fn national_default_speeds_by_their_codes() {
    let sp = |v| default_speed(v, &way(&[("highway", "secondary")]), false);
    assert_eq!(sp("DE:urban"), Some(50.0));
    assert_eq!(sp("DE:rural"), Some(100.0));
    assert!((sp("GB:nsl_single").unwrap() - 96.56).abs() < 0.01, "60 mph");
    assert!((sp("GB:nsl_dual").unwrap() - 112.65).abs() < 0.01, "70 mph");
    assert!((sp("GB:nsl_restricted").unwrap() - 48.28).abs() < 0.01, "30 mph");
    assert_eq!(sp("FR:rural"), Some(80.0));
    assert_eq!(sp("RU:urban"), Some(60.0));
    assert_eq!(sp("JP:express"), Some(100.0));
    assert_eq!(sp("BE-VLG:rural"), Some(70.0), "a subdivision's own");
    assert_eq!(sp("CA:ON:urban"), Some(50.0), "Canada writes the province second");
    assert_eq!(sp("de:urban"), Some(50.0));
    assert_eq!(sp("DE:zone30"), Some(30.0));
    assert_eq!(sp("DE:zone:30"), Some(30.0));
    assert_eq!(sp("DE:30"), Some(30.0));
    assert!((sp("GB:zone20").unwrap() - 32.19).abs() < 0.01, "Britain's zones are in mph");
    assert_eq!(sp("DE:zone"), None);
    assert_eq!(sp("DE:living_street"), Some(6.0), "walking pace");
    assert_eq!(sp("DE:bicycle_road"), Some(30.0));
    assert_eq!(sp("DE:motorway"), None, "no limit on a German motorway");
    assert_eq!(sp("XX:urban"), None);
    assert_eq!(sp("DE:sign"), None);
    assert_eq!(sp("urban"), None);
    assert_eq!(sp("ÄÖ:urban"), None);
    let ms = |tags: &[(&str, &str)]| maxspeed(&way(tags), false);
    assert_eq!(ms(&[("highway", "secondary"), ("maxspeed", "DE:rural")]), Some(100.0));
    assert_eq!(
        ms(&[("highway", "secondary"), ("maxspeed", "70"), ("source:maxspeed", "DE:rural")]),
        Some(70.0),
        "a number wins"
    );
    assert_eq!(ms(&[("highway", "residential"), ("source:maxspeed", "DE:urban")]), Some(50.0));
    assert_eq!(
        ms(&[("highway", "residential"), ("maxspeed:type", "GB:nsl_restricted")]).map(f32::round),
        Some(48.0)
    );
    assert_eq!(ms(&[("highway", "residential"), ("zone:maxspeed", "DE:30")]), Some(30.0));
    assert_eq!(ms(&[("highway", "residential")]), None, "no speed stays unknown");
    assert_eq!(
        default_speed("DE:motorway", &way(&[("highway", "motorway")]), false),
        Some(150.0),
        "unrestricted German motorway parses as 150 km/h on motorways"
    );
    assert!((sp("US:rural").unwrap() - 88.51).abs() < 0.02, "55 mph");
    assert!((sp("US:motorway").unwrap() - 104.61).abs() < 0.02, "65 mph");
    assert!((sp("US:zone25").unwrap() - 40.23).abs() < 0.02, "US zones are in mph");
}

#[test]
fn custom_default_speeds_tsv_overrides_and_extends_statutory_table() {
    let tsv = "\
# Custom overrides
DE\turban\t40
DE\tzone30\t22
DE\twalk\t8
XX\turban\t45
XX\trural\t85
YY\turban\t35 MPH
";
    let custom = DefaultSpeeds::parse_tsv(tsv).unwrap();
    assert_eq!(custom.len(), 6);
    let w = way(&[("highway", "secondary")]);
    assert_eq!(default_speed_with("DE:urban", &w, false, Some(&custom)), Some(40.0));
    assert_eq!(default_speed_with("DE:zone30", &w, false, Some(&custom)), Some(22.0));
    assert_eq!(default_speed_with("DE:zone:30", &w, false, Some(&custom)), Some(22.0));
    assert_eq!(default_speed_with("DE:ZONE:30", &w, false, Some(&custom)), Some(22.0));
    assert_eq!(default_speed_with("DE:walk", &w, false, Some(&custom)), Some(8.0));
    assert_eq!(default_speed_with("DE:rural", &w, false, Some(&custom)), Some(100.0), "falls back to statutory");
    assert_eq!(default_speed_with("XX:urban", &w, false, Some(&custom)), Some(45.0));
    assert_eq!(default_speed_with("XX:rural", &w, false, Some(&custom)), Some(85.0));
    assert!((default_speed_with("YY:zone20", &w, false, Some(&custom)).unwrap() - 32.19).abs() < 0.02);
    assert!((default_speed_with("YY:ZONE:20", &w, false, Some(&custom)).unwrap() - 32.19).abs() < 0.02);
    assert_eq!(default_speed_with("DE:ZONE:30", &w, false, None), Some(30.0));
    // Reject != 3 columns and invalid speeds at load time.
    assert!(DefaultSpeeds::parse_tsv("BAD_LINE_ONLY_TWO\tCOLS\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\turban\t50\textra\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\turban\t50\t\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\t\t50\n").is_err());
    let bad_speed = DefaultSpeeds::parse_tsv("DE\turban\tnot_a_speed\n").unwrap_err().to_string();
    assert!(bad_speed.contains("line 1") && bad_speed.contains("not_a_speed"), "{bad_speed}");
    assert!(DefaultSpeeds::parse_tsv("DE\turban\t0\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\turban\t-20\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\turban\tnone\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\trural\tnone\n").is_err());
    assert!(DefaultSpeeds::parse_tsv("DE\tmotorway\tnone\n").is_ok());

    // Custom entry returning None from parse_speed for a road class falls through to statutory defaults.
    let none_motorway = DefaultSpeeds::parse_tsv("DE\tmotorway\tnone\n").unwrap();
    let secondary = way(&[("highway", "secondary")]);
    assert_eq!(default_speed_with("DE:express", &secondary, false, Some(&none_motorway)), Some(100.0));
    assert_eq!(default_speed_with("DE:motorway", &secondary, false, Some(&none_motorway)), None);
    assert_eq!(
        default_speed_with("DE:motorway", &way(&[("highway", "motorway")]), false, Some(&none_motorway)),
        Some(150.0)
    );
}

#[test]
fn spanish_urban_speed_uses_layout_and_numeric_limits_win() {
    let ms = |tags: &[(&str, &str)], backward| maxspeed(&way(tags), backward);
    // Barcelona way 76352951: three lanes in one direction.
    for flow in ["yes", "true", "1", "-1"] {
        let tags = [("highway", "tertiary"), ("maxspeed:type", "ES:urban"), ("lanes", "3"), ("oneway", flow)];
        assert_eq!(ms(&tags, false), Some(50.0));
        assert_eq!(ms(&tags, true), Some(50.0));
    }
    for (lanes, expected) in [("1", 30.0), ("2", 30.0), ("3", 30.0), ("4", 50.0), ("6", 50.0), ("unknown", 30.0)] {
        assert_eq!(
            ms(&[("highway", "tertiary"), ("maxspeed", "ES:urban"), ("lanes", lanes)], false),
            Some(expected)
        );
    }
    for highway in ["living_street", "pedestrian"] {
        assert_eq!(ms(&[("highway", highway), ("source:maxspeed", "ES:urban")], false), Some(20.0));
        assert_eq!(
            ms(&[("highway", highway), ("maxspeed", "10"), ("maxspeed:type", "ES:urban")], false),
            Some(10.0)
        );
    }
    let tags = [
        ("highway", "tertiary"),
        ("maxspeed", "ES:urban"),
        ("lanes", "3"),
        ("lanes:forward", "2"),
        ("lanes:backward", "1"),
    ];
    assert_eq!(ms(&tags, false), Some(50.0));
    assert_eq!(ms(&tags, true), Some(30.0));
    assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "3"), ("lanes:backward", "1")], false), Some(50.0));
    assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "4"), ("lanes:both_ways", "1")], false), Some(30.0));
    assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "2"), ("junction", "roundabout")], false), Some(50.0));
    assert_eq!(
        ms(&[("maxspeed", "ES:urban"), ("lanes", "2"), ("junction", "roundabout"), ("oneway", "no")], false),
        Some(30.0)
    );
    // No speed or no sidewalk does not prove a single-platform street.
    assert_eq!(
        ms(&[("highway", "tertiary"), ("zone:maxspeed", " es : URBAN "), ("sidewalk", "no")], false),
        Some(30.0)
    );
    assert_eq!(ms(&[("highway", "living_street")], false), None);
    let tags = [
        ("highway", "tertiary"),
        ("maxspeed", "40"),
        ("maxspeed:forward", "ES:urban"),
        ("maxspeed:backward", "25"),
        ("lanes", "4"),
    ];
    assert_eq!(ms(&tags, false), Some(40.0), "a posted number wins over a named default");
    assert_eq!(ms(&tags, true), Some(25.0), "directional posted numbers still win");
}

#[test]
fn oneways_for_bikes() {
    assert_eq!(bike_directions(&way(&[("highway", "residential")])), (true, true));
    assert_eq!(bike_directions(&way(&[("highway", "residential"), ("oneway", "yes")])), (true, false));
    assert_eq!(bike_directions(&way(&[("highway", "residential"), ("oneway", "-1")])), (false, true));
    assert_eq!(
        bike_directions(&way(&[("highway", "residential"), ("oneway", "yes"), ("oneway:bicycle", "no")])),
        (true, true)
    );
    assert_eq!(
        bike_directions(&way(&[("highway", "residential"), ("oneway", "yes"), ("cycleway", "opposite_lane")])),
        (true, true)
    );
    assert_eq!(bike_directions(&way(&[("highway", "residential"), ("junction", "roundabout")])), (true, false));
}

#[test]
fn bike_access() {
    assert!(bike_way_access(&way(&[("highway", "residential")])));
    assert!(!bike_way_access(&way(&[("highway", "motorway")])));
    assert!(!bike_way_access(&way(&[("highway", "residential"), ("access", "private")])));
    assert!(bike_way_access(&way(&[("highway", "residential"), ("access", "private"), ("bicycle", "yes")])));
    // A cycleway is for bikes unless it's closed, generally or to bikes,
    // with nothing opening it to bikes.
    assert!(bike_way_access(&way(&[("highway", "cycleway")])));
    assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("access", "no")])));
    assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("access", "private")])));
    assert!(bike_way_access(&way(&[("highway", "cycleway"), ("access", "no"), ("bicycle", "designated")])));
    assert!(bike_way_access(&way(&[("highway", "cycleway"), ("access", "destination")])));
    assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("bicycle", "no")])));
}

#[test]
fn graphhopper_bike_priorities() {
    let p = |t: &[(&str, &str)]| bike_priority(&way(t));
    assert_eq!(p(&[("highway", "residential")]), 1.1);
    assert_eq!(p(&[("highway", "tertiary")]), 1.0);
    assert_eq!(p(&[("highway", "secondary")]), 0.8);
    assert_eq!(p(&[("highway", "primary")]), 0.5);
    assert_eq!(p(&[("highway", "trunk")]), 0.1);
    assert_eq!(p(&[("highway", "cycleway")]), 1.3);
    assert_eq!(p(&[("highway", "cycleway"), ("foot", "designated")]), 1.2);
    assert_eq!(p(&[("highway", "footway")]), 0.9);
    assert_eq!(p(&[("highway", "footway"), ("bicycle", "yes")]), 1.2);
    assert_eq!(p(&[("highway", "steps")]), 0.5);
    assert_eq!(p(&[("highway", "secondary"), ("cycleway", "lane")]), 0.9, "a bike lane is one step better");
    assert_eq!(p(&[("highway", "primary"), ("cycleway", "track")]), 1.3);
    assert_eq!(
        p(&[("highway", "residential"), ("maxspeed", "80")]),
        1.0,
        "fast side streets lose the preference"
    );
    assert_eq!(
        p(&[("highway", "tertiary"), ("maxspeed", "20")]),
        1.1,
        "streets posted 30 km/h or less are preferred"
    );
    assert_eq!(p(&[("highway", "tertiary"), ("maxspeed", "25 mph")]), 1.0, "25 mph is 40 km/h: not slow enough");
}

#[test]
fn graphhopper_bike_speeds() {
    assert_eq!(bike_speed(&way(&[("highway", "residential")]), false), (18.0, 18.0));
    assert_eq!(bike_speed(&way(&[("highway", "footway")]), false), (6.0, 6.0));
    assert_eq!(bike_speed(&way(&[("highway", "footway"), ("bicycle", "designated")]), false), (18.0, 18.0));
    assert_eq!(bike_speed(&way(&[("highway", "residential"), ("surface", "gravel")]), false), (12.0, 12.0));
    assert_eq!(bike_speed(&way(&[("highway", "living_street"), ("maxspeed", "10")]), false), (10.0, 10.0));
}

#[test]
fn how_busy_a_street_is() {
    assert_eq!(
        traffic_level(RoadClass::Secondary, false, None, None),
        BUSY,
        "a secondary with no posted speed stays busy"
    );
    assert_eq!(
        traffic_level(RoadClass::Secondary, false, Some(40.2), None),
        MODERATE,
        "25 mph takes half a point off"
    );
    assert_eq!(traffic_level(RoadClass::Tertiary, false, Some(56.3), None), BUSY, "35 mph adds a point");
    assert_eq!(traffic_level(RoadClass::Tertiary, false, None, Some(4)), BUSY);
    assert_eq!(traffic_level(RoadClass::Residential, false, None, None), QUIET);
    assert_eq!(traffic_level(RoadClass::Primary, false, None, None), BUSY);
    // Lanes count per direction: two lanes one way are as busy as four both ways.
    let level = |tags: &[(&str, &str)]| traffic_level(RoadClass::Tertiary, false, None, traffic_lanes(&way(tags)));
    assert_eq!(level(&[("lanes", "2")]), MODERATE, "two lanes, one each way");
    assert_eq!(level(&[("lanes", "2"), ("oneway", "yes")]), BUSY, "two lanes, both one way");
    assert_eq!(level(&[("lanes", "2"), ("oneway", "-1")]), BUSY);
    assert_eq!(
        level(&[("lanes", "1"), ("oneway", "yes")]),
        MODERATE,
        "one lane one way is still a narrow street"
    );
    assert_eq!(level(&[("oneway", "yes")]), MODERATE, "no lanes tagged, nothing added");
    assert_eq!(traffic_lanes(&way(&[("lanes", "3"), ("oneway", "yes")])), Some(6));
}

/// `lanes` reads leading digits, doubled for a tagged oneway.
#[test]
fn lanes_both_ways_doubles_tagged_oneways() {
    for (value, expected) in [
        ("4", Some(4)),
        (" 3", Some(3)),
        ("2;3", Some(2)),
        ("3.5", Some(3)),
        ("4 lanes", Some(4)),
        ("abc", None),
        ("", None),
        ("none", None),
        ("-2", None),
        ("0", None),
    ] {
        assert_eq!(traffic_lanes(&way(&[("lanes", value)])), expected, "lanes={value:?}");
    }
    for (oneway, doubled) in [
        ("yes", true),
        ("true", true),
        ("1", true),
        ("-1", true),
        ("no", false),
        ("reversible", false),
        ("alternating", false),
    ] {
        let n = traffic_lanes(&way(&[("lanes", "2;3"), ("oneway", oneway)]));
        assert_eq!(n, Some(if doubled { 4 } else { 2 }), "oneway={oneway}");
    }
    // Not an untagged roundabout, and not lanes:forward / lanes:backward.
    assert_eq!(traffic_lanes(&way(&[("lanes", "2"), ("junction", "roundabout")])), Some(2));
    assert_eq!(traffic_lanes(&way(&[("lanes", "2"), ("lanes:forward", "2")])), Some(2));
    assert_eq!(traffic_lanes(&way(&[("oneway", "yes")])), None);
}

#[test]
fn bike_infrastructure() {
    let k = |t: &[(&str, &str)]| bike_infra(&way(t));
    assert_eq!(k(&[("highway", "cycleway")]), INFRA_PATH);
    assert_eq!(k(&[("highway", "footway"), ("bicycle", "designated")]), INFRA_PATH);
    assert_eq!(k(&[("highway", "footway"), ("bicycle", "yes")]), INFRA_NONE, "a sidewalk you may ride on");
    assert_eq!(k(&[("highway", "secondary"), ("cycleway:right", "track")]), INFRA_PROTECTED);
    assert_eq!(k(&[("highway", "tertiary"), ("cycleway", "lane")]), INFRA_PAINT);
    assert_eq!(k(&[("highway", "residential"), ("cycleway", "shared_lane")]), INFRA_SHARROW);
    assert_eq!(k(&[("highway", "residential")]), INFRA_NONE);
    assert_eq!(
        k(&[("highway", "secondary"), ("cycleway:both", "lane"), ("cycleway:both:separation", "flex_post")]),
        INFRA_PROTECTED
    );
    assert_eq!(
        k(&[("highway", "primary"), ("cycleway:right", "lane"), ("cycleway:right:separation", "solid_line")]),
        INFRA_PAINT
    );
    // Representative urban street tagging combinations.
    for (tags, kind) in [
        (
            &[("highway", "primary"), ("oneway", "yes"), ("cycleway:left", "no"), ("cycleway:right", "lane")][..],
            INFRA_PAINT,
        ),
        (
            &[("highway", "primary"), ("cycleway:left", "lane"), ("cycleway:right", "shared_lane")],
            INFRA_PAINT,
        ),
        (&[("highway", "primary"), ("cycleway", "shared_lane")], INFRA_SHARROW),
        (&[("highway", "secondary"), ("cycleway", "track")], INFRA_PROTECTED),
        // Protected one way, paint the other: as a whole, the better of the two.
        (
            &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "lane")],
            INFRA_PROTECTED,
        ),
        (&[("highway", "primary"), ("cycleway:left", "separate"), ("cycleway:right", "no")], INFRA_NONE),
        (
            &[("highway", "primary"), ("cycleway:left", "separate"), ("cycleway:right", "lane")],
            INFRA_PAINT,
        ),
        (&[("highway", "primary"), ("cycleway:both", "no")], INFRA_NONE),
        (&[("highway", "primary"), ("cycleway", "shoulder")], INFRA_NONE),
        (
            &[
                ("highway", "residential"),
                ("bicycle_road", "yes"),
                ("cycleway:both", "shared_lane"),
                ("cycleway:both:lane", "pictogram"),
            ],
            INFRA_SHARROW,
        ),
        (&[("highway", "residential"), ("bicycle_road", "yes")], INFRA_SHARROW),
        (&[("highway", "cycleway"), ("cycleway", "crossing")], INFRA_PATH),
        (&[("highway", "footway"), ("cycleway", "crossing")], INFRA_NONE),
        (&[("highway", "cycleway"), ("bicycle", "dismount")], INFRA_NONE),
        (&[("highway", "cycleway"), ("access", "private")], INFRA_NONE),
        (&[("highway", "cycleway"), ("access", "private"), ("bicycle", "permissive")], INFRA_PATH),
        (&[("highway", "path"), ("bicycle", "designated"), ("access", "no")], INFRA_PATH),
    ] {
        assert_eq!(k(tags), kind, "{tags:?}");
    }
    // Protection however it's tagged; paint, a buffer or the other side's posts aren't.
    let lane = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "no"), ("cycleway:right", "lane")];
    for (key, value, kind) in [
        ("cycleway:right:separation", "flex_post", INFRA_PROTECTED),
        ("cycleway:right:separation:left", "kerb", INFRA_PROTECTED),
        ("cycleway:both:separation", "parking_lane", INFRA_PROTECTED),
        ("cycleway:separation", "solid_line;bollard", INFRA_PROTECTED),
        ("cycleway:right:lane:separation", "planter", INFRA_PROTECTED),
        ("cycleway:right:separation", "solid_line", INFRA_PAINT),
        ("cycleway:right:separation:left", "buffer", INFRA_PAINT),
        ("cycleway:left:separation", "flex_post", INFRA_PAINT),
    ] {
        let mut tags = lane.to_vec();
        tags.push((key, value));
        assert_eq!(k(&tags), kind, "{key}={value}");
    }
    // The way as a whole is the better of its two directions.
    assert_eq!(
        k(&[("highway", "secondary"), ("cycleway:both", "lane"), ("cycleway:right:separation", "flex_post")]),
        INFRA_PROTECTED,
        "posts on one side: protected riding that way"
    );
}

/// Directional cycleway access and infrastructure rules (docs/TAGS.md).
#[test]
fn tags_read_directional_cycleway_rules() {
    let dirs = |t: &[(&str, &str)]| bike_directions(&way(t));
    let one = [("highway", "secondary"), ("oneway", "yes")];
    let with = |extra: &[(&'static str, &'static str)]| [&one[..], extra].concat();
    // Lanes with the flow on both sides of a one-way don't open it the other way.
    assert_eq!(dirs(&with(&[("cycleway:both", "lane")])), (true, false));
    assert_eq!(dirs(&with(&[("cycleway:both", "separate")])), (true, false));
    // A contraflow lane opens it, however it's said, without closing the flow.
    for extra in [
        &[("cycleway:left", "lane"), ("cycleway:left:oneway", "-1")][..],
        &[("cycleway:both", "lane"), ("cycleway:both:oneway", "no")],
        &[("cycleway", "lane"), ("cycleway:oneway", "no")],
        &[("cycleway", "opposite_share_busway")],
        &[("cycleway:both", "opposite_lane")],
    ] {
        assert_eq!(dirs(&with(extra)), (true, true), "{extra:?}");
    }
    // On a street flowing against its drawing, a lane with the flow opens nothing.
    let back = [("highway", "secondary"), ("oneway", "-1")];
    assert_eq!(
        dirs(&[&back[..], &[("cycleway:right", "lane"), ("cycleway:right:oneway", "-1")]].concat()),
        (false, true)
    );
    assert_eq!(
        dirs(&[&back[..], &[("cycleway:left", "lane"), ("cycleway:left:oneway", "yes")]].concat()),
        (true, true)
    );
    // A two-way tag on a side with nothing on it opens nothing.
    assert_eq!(dirs(&with(&[("cycleway:both:oneway", "no")])), (true, false));

    let d = |t: &[(&str, &str)]| bike_infra_directions(&way(t));
    // A roundabout runs one way, its lanes too.
    assert_eq!(
        d(&[("highway", "secondary"), ("junction", "roundabout"), ("cycleway:right", "track")]),
        (INFRA_PROTECTED, INFRA_NONE)
    );
    // A cycleway drawn as its own way opposite is a track there: one each side.
    assert_eq!(
        d(&[("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "separate")]),
        (INFRA_PROTECTED, INFRA_NONE)
    );
    // A side's own marking and separation win over the general ones.
    let lane = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:right", "lane")];
    let k = |extra: &[(&'static str, &'static str)]| bike_infra(&way(&[&lane[..], extra].concat()));
    assert_eq!(k(&[("cycleway:lane", "pictogram"), ("cycleway:right:lane", "exclusive")]), INFRA_PAINT);
    assert_eq!(k(&[("cycleway:lane", "pictogram")]), INFRA_SHARROW);
    assert_eq!(k(&[("cycleway:separation", "bollard"), ("cycleway:right:separation", "no")]), INFRA_PAINT);
    assert_eq!(k(&[("cycleway:separation", "bollard"), ("cycleway:left:separation", "no")]), INFRA_PROTECTED);
    assert_eq!(k(&[("cycleway:right:separation", "solid_line; flex_post")]), INFRA_PROTECTED);
}

#[test]
fn lone_tracks_on_one_way_streets_follow_the_country_habit() {
    // Expected drawing-order directions, independent of the near-side calculation.
    for (oneway, left_hand, left, right) in [
        ("yes", false, (false, true), (true, false)),
        ("yes", true, (true, false), (false, true)),
        ("-1", false, (false, true), (true, false)),
        ("-1", true, (true, false), (false, true)),
    ] {
        for (side, by_side) in [(Side::Left, left), (Side::Right, right)] {
            let key = format!("cycleway:{}", side.as_str());
            let tags = [("highway", "secondary"), ("oneway", oneway), ("oneway:bicycle", "no"), (&key, "track")];
            for habit in [TrackHabit::BySide, TrackHabit::TwoWay] {
                let rules = Rules {
                    left_hand,
                    one_way_tracks: habit,
                    ..Rules::default()
                };
                let raw = way(&tags);
                let w = Implied::new(&raw, rules);
                let want = if habit == TrackHabit::TwoWay { (true, true) } else { by_side };
                assert_eq!(serves(&w, side), want, "{oneway}, {left_hand}, {side:?}, {habit:?}");
                assert_eq!(track_directions(&w), want);
                assert_eq!(track_held(&w), habit == TrackHabit::BySide);
                assert_eq!(
                    bike_infra_directions(&w),
                    (
                        if want.0 { INFRA_PROTECTED } else { INFRA_NONE },
                        if want.1 { INFRA_PROTECTED } else { INFRA_NONE }
                    )
                );
                assert_eq!(WithoutTracks(&w).one_way_tracks(), habit);
                assert_eq!(OpenBike(&w).one_way_tracks(), habit);
                let direction_key = format!("cycleway:{}:oneway", side.as_str());
                for (own, explicit) in [("yes", (true, false)), ("-1", (false, true)), ("no", (true, true))] {
                    let explicit_tags = [&tags[..], &[(&direction_key, own)]].concat();
                    let raw = way(&explicit_tags);
                    assert_eq!(serves(&Implied::new(&raw, rules), side), explicit);
                }
            }
        }
    }
}

#[test]
fn lone_track_habits_leave_other_direction_rules_alone() {
    let base = [
        ("highway", "secondary"),
        ("oneway", "yes"),
        ("oneway:bicycle", "no"),
        ("cycleway:left", "track"),
    ];
    for habit in [TrackHabit::BySide, TrackHabit::TwoWay] {
        let rules = Rules {
            one_way_tracks: habit,
            ..Rules::default()
        };
        let serves_left = |tags: &[(&str, &str)]| serves(&Implied::new(&way(tags), rules), Side::Left);
        for key in ["cycleway:left:oneway", "cycleway:both:oneway", "cycleway:oneway"] {
            for (value, want) in [
                ("yes", (true, false)),
                ("1", (true, false)),
                ("true", (true, false)),
                ("-1", (false, true)),
                ("no", (true, true)),
            ] {
                assert_eq!(serves_left(&[&base[..], &[(key, value)]].concat()), want, "{key}={value}, {habit:?}");
            }
        }
        for other in [
            "track",
            "opposite_track",
            "lane",
            "opposite_lane",
            "buffered_lane",
            "separate",
            "opposite",
            "share_busway",
            "opposite_share_busway",
        ] {
            assert_eq!(
                serves_left(&[&base[..], &[("cycleway:right", other)]].concat()),
                (true, false),
                "{other}, {habit:?}"
            );
        }
        // Without a lift the track still carries the traffic flow.
        let no_lift = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "track")];
        assert_eq!(serves_left(&no_lift), (true, false));
        let want = if habit == TrackHabit::TwoWay { (true, true) } else { (false, true) };
        for lift in ["yes", "designated"] {
            assert_eq!(serves_left(&[&no_lift[..], &[("bicycle:backward", lift)]].concat()), want);
        }
        for other in ["no", "shared_lane", "shoulder", "unknown"] {
            assert_eq!(serves_left(&[&base[..], &[("cycleway:right", other)]].concat()), want);
        }
        // An unrecognised facility direction falls through to the habit.
        assert_eq!(serves_left(&[&base[..], &[("cycleway:left:oneway", "unknown")]].concat()), want);
        for key in ["cycleway", "cycleway:both"] {
            let tags = [("highway", "secondary"), ("oneway", "yes"), ("oneway:bicycle", "no"), (key, "track")];
            let raw = way(&tags);
            let w = Implied::new(&raw, rules);
            assert_eq!(bike_infra_directions(&w), (INFRA_PROTECTED, INFRA_NONE));
        }
        for value in ["lane", "opposite_track", "opposite_lane"] {
            let tags = [("highway", "secondary"), ("oneway", "yes"), ("oneway:bicycle", "no"), ("cycleway:left", value)];
            assert_eq!(serves_left(&tags), if value.starts_with("opposite") { (false, true) } else { (true, false) });
        }
        // Rule 2 still makes a lone track on a two-way street two-way.
        assert_eq!(serves_left(&[("highway", "secondary"), ("cycleway:left", "track")]), (true, true));
        let roundabout = [
            ("highway", "secondary"),
            ("junction", "roundabout"),
            ("oneway:bicycle", "no"),
            ("cycleway:left", "track"),
        ];
        assert_eq!(serves_left(&roundabout), want);
        assert_eq!(serves_left(&[&roundabout[..], &[("oneway", "no")]].concat()), (true, true));
    }
}

#[test]
fn lone_track_country_rules_reach_stored_infra_and_priority() {
    let tags = [
        ("highway", "secondary"),
        ("oneway", "yes"),
        ("oneway:bicycle", "no"),
        ("cycleway:left", "track"),
    ];
    for id in ["AR", "FR", "US"] {
        let rules = crate::countries::rules_for(id);
        // Also exercise the conditional-access wrapper around Implied.
        for extra in [&[][..], &[("bicycle:conditional", "yes @ (2026-10-15)")][..]] {
            let w = under(rules, &[&tags[..], extra].concat()).unwrap();
            let two_way = id == "AR";
            assert_eq!(
                (w.infra_for(false), w.infra_for(true)),
                (if two_way { INFRA_PROTECTED } else { INFRA_NONE }, INFRA_PROTECTED),
                "{id}"
            );
            assert_eq!(w.infra & INFRA_TRACK_HELD != 0, !two_way, "{id}");
            assert_eq!(w.bike_priority, if two_way { sidewinder_core::kinds::TRACK_PRIORITY } else { 0.8 }, "{id}");
        }
    }
    assert!(crate::countries::rules_for("US").is_default());
}

/// GraphHopper credits a track to the whole way; a track that carries one
/// direction is left out of the stored priority and flagged.
#[test]
fn a_one_way_track_is_held_out_of_the_way_priority() {
    let both = [("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "no")];
    assert!(!track_held(&way(&both)), "rule 2: two-way");
    assert_eq!(stored_bike_priority(&way(&both)), sidewinder_core::kinds::TRACK_PRIORITY);
    let paired = [("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "lane")];
    assert!(track_held(&way(&paired)));
    assert_eq!(stored_bike_priority(&way(&paired)), 0.9, "the secondary with its painted lane");
    assert_eq!(
        bike_priority(&way(&paired)),
        sidewinder_core::kinds::TRACK_PRIORITY,
        "GraphHopper's own reading"
    );
    let one_way = [("highway", "tertiary"), ("oneway", "yes"), ("cycleway:left", "track")];
    assert!(track_held(&way(&one_way)));
    assert!(!track_held(&way(&[("highway", "secondary"), ("cycleway:both", "track")])), "a track each way");
}

#[test]
fn bike_infrastructure_by_direction() {
    let d = |t: &[(&str, &str)]| bike_infra_directions(&way(t));
    for (tags, along, against) in [
        // A one-sided track with a lane opposite carries its own side's
        // traffic: 14th St NW, San Jacinto Blvd, E Yesler Way and Chouteau
        // Ave as mapped (protected eastbound, paint westbound), then
        // Bayshore Blvd the other way round.
        (
            &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "lane")][..],
            INFRA_PAINT,
            INFRA_PROTECTED,
        ),
        (
            &[("highway", "secondary"), ("cycleway:left", "lane"), ("cycleway:right", "track")],
            INFRA_PROTECTED,
            INFRA_PAINT,
        ),
        // With nothing (or sharrows) opposite, it is two-way; so is
        // Chouteau once OSM says so.
        (
            &[("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "no")],
            INFRA_PROTECTED,
            INFRA_PROTECTED,
        ),
        (
            &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "shared_lane")],
            INFRA_PROTECTED,
            INFRA_PROTECTED,
        ),
        (
            &[
                ("highway", "secondary"),
                ("cycleway:left", "track"),
                ("cycleway:right", "lane"),
                ("cycleway:left:oneway", "no"),
            ],
            INFRA_PROTECTED,
            INFRA_PROTECTED,
        ),
        // Tracks on both sides are two one-way tracks; a one-sided lane carries the traffic beside it.
        (&[("highway", "secondary"), ("cycleway:both", "track")], INFRA_PROTECTED, INFRA_PROTECTED),
        (&[("highway", "secondary"), ("cycleway:left", "lane")], INFRA_NONE, INFRA_PAINT),
        // An explicit :oneway wins.
        (
            &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:left:oneway", "-1")],
            INFRA_NONE,
            INFRA_PROTECTED,
        ),
        (
            &[("highway", "secondary"), ("cycleway:right", "lane"), ("cycleway:left", "no")],
            INFRA_PAINT,
            INFRA_NONE,
        ),
        (
            &[("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "track")],
            INFRA_PROTECTED,
            INFRA_NONE,
        ),
        (
            &[("highway", "residential"), ("oneway", "yes"), ("cycleway", "opposite_lane")],
            INFRA_NONE,
            INFRA_PAINT,
        ),
        (
            &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:left:oneway", "no")],
            INFRA_PROTECTED,
            INFRA_PROTECTED,
        ),
        (
            &[
                ("highway", "secondary"),
                ("oneway", "yes"),
                ("cycleway:left", "track"),
                ("cycleway:right", "lane"),
            ],
            INFRA_PROTECTED,
            INFRA_NONE,
        ),
        (
            &[("highway", "secondary"), ("oneway", "-1"), ("cycleway:right", "lane")],
            INFRA_NONE,
            INFRA_PAINT,
        ),
        (
            &[
                ("highway", "secondary"),
                ("oneway", "yes"),
                ("cycleway:right", "lane"),
                ("cycleway:right:oneway", "-1"),
            ],
            INFRA_NONE,
            INFRA_PAINT,
        ),
        (&[("highway", "secondary"), ("cycleway", "lane")], INFRA_PAINT, INFRA_PAINT),
        (&[("highway", "cycleway")], INFRA_PATH, INFRA_PATH),
        (&[("highway", "residential"), ("bicycle_road", "yes")], INFRA_SHARROW, INFRA_SHARROW),
    ] {
        assert_eq!(d(tags), (along, against), "{tags:?}");
    }
    // Old graphs (no marker) read one kind both ways.
    let old = WayInfo {
        infra: INFRA_PAINT,
        ..Default::default()
    };
    assert_eq!((old.infra_for(false), old.infra_for(true)), (INFRA_PAINT, INFRA_PAINT));
    let new = WayInfo {
        infra: INFRA_BY_DIRECTION | INFRA_PAINT | (INFRA_PROTECTED << 3),
        ..Default::default()
    };
    assert_eq!(
        (new.infra_for(false), new.infra_for(true), new.infra_best()),
        (INFRA_PAINT, INFRA_PROTECTED, INFRA_PROTECTED)
    );
}

fn under(rules: Rules, tags: &[(&str, &str)]) -> Option<WayInfo> {
    let date = crate::conditional::Date::parse("2026-10-15").unwrap();
    way_info_in(&way(tags), 1, date, rules, &mut |_| 0).map(|x| x.0)
}

const LONDON: Rules = Rules {
    left_hand: true,
    defaults: Defaults::EnglandWales,
    one_way_tracks: TrackHabit::BySide,
};
const TOKYO: Rules = Rules {
    left_hand: true,
    defaults: Defaults::Japan,
    one_way_tracks: TrackHabit::BySide,
};
const PARIS: Rules = Rules {
    left_hand: false,
    defaults: Defaults::TrunkClosed,
    one_way_tracks: TrackHabit::BySide,
};

const BRISBANE: Rules = Rules {
    left_hand: true,
    defaults: Defaults::FootpathRiding,
    one_way_tracks: TrackHabit::BySide,
};

#[test]
fn footpaths_are_ridden_where_anyone_may_ride_them() {
    let speeds = |rules, tags: &[(&str, &str)]| under(rules, tags).map(|w| (w.bike_speed_fwd, w.bike_speed_bwd));
    let footway = [("highway", "footway")];
    let sidewalk = [("highway", "footway"), ("footway", "sidewalk")];
    assert_eq!(speeds(BRISBANE, &sidewalk), speeds(Rules::default(), &sidewalk), "a sidewalk stays pushed");
    assert_eq!(speeds(Rules::default(), &footway), Some((6.0, 6.0)), "pushed under GraphHopper's rules");
    assert_eq!(speeds(BRISBANE, &footway), Some((12.0, 12.0)), "ridden in Brisbane");
    let (gh, au) = (under(Rules::default(), &footway).unwrap(), under(BRISBANE, &footway).unwrap());
    assert_eq!(gh.bike_priority, au.bike_priority, "no more wanted than before");
    assert_eq!(gh.has3(W3_FOOTWAY), au.has3(W3_FOOTWAY), "Calm's footway factor stands");
    // A footway that says something for itself keeps it.
    assert_eq!(
        speeds(BRISBANE, &[("highway", "footway"), ("bicycle", "dismount")]),
        speeds(Rules::default(), &[("highway", "footway"), ("bicycle", "dismount")])
    );
    assert_eq!(
        under(BRISBANE, &[("highway", "footway"), ("bicycle", "no")]).map(|w| w.has3(W3_FOOTWAY)),
        Some(true)
    );
    assert_eq!(speeds(BRISBANE, &[("highway", "footway"), ("bicycle", "designated")]), Some((18.0, 18.0)));
    assert_eq!(
        speeds(BRISBANE, &[("highway", "pedestrian")]),
        speeds(Rules::default(), &[("highway", "pedestrian")]),
        "a mall isn't a footpath"
    );
    assert_eq!(speeds(BRISBANE, &[("highway", "steps")]), speeds(Rules::default(), &[("highway", "steps")]));
}

#[test]
fn the_default_rules_are_way_info_on_exactly() {
    let date = crate::conditional::Date::parse("2026-10-15").unwrap();
    for tags in [
        &[("highway", "secondary"), ("cycleway:left", "lane")][..],
        &[("highway", "footway"), ("designation", "public_footpath")],
        &[("highway", "cycleway")],
        &[("highway", "trunk")],
    ] {
        let a = way_info_on(&way(tags), 1, date, &mut |_| 0).map(|x| bytemuck::bytes_of(&x.0).to_vec());
        let b = way_info_in(&way(tags), 1, date, Rules::default(), &mut |_| 0).map(|x| bytemuck::bytes_of(&x.0).to_vec());
        assert_eq!(a, b, "{tags:?}");
    }
}

#[test]
fn lanes_serve_the_left_where_traffic_drives_on_the_left() {
    let dirs = |w: WayInfo| (w.infra_for(false), w.infra_for(true));
    // Mapped as in London and Tokyo: a lane on one side of a two-way street.
    let left = [("highway", "secondary"), ("cycleway:left", "lane")];
    let right = [("highway", "secondary"), ("cycleway:right", "lane"), ("cycleway:both", "no")];
    assert_eq!(dirs(under(Rules::default(), &left).unwrap()), (INFRA_NONE, INFRA_PAINT));
    assert_eq!(dirs(under(LONDON, &left).unwrap()), (INFRA_PAINT, INFRA_NONE));
    assert_eq!(dirs(under(TOKYO, &right).unwrap()), (INFRA_NONE, INFRA_PAINT));
    // A one-sided track with nothing opposite is two-way on either side of the road.
    let track = [("highway", "primary"), ("cycleway:left", "track")];
    assert_eq!(dirs(under(LONDON, &track).unwrap()), (INFRA_PROTECTED, INFRA_PROTECTED));
    // A one-way street's lanes carry its flow, whichever side they're on.
    let oneway = [("highway", "tertiary"), ("oneway", "yes"), ("cycleway:right", "lane")];
    assert_eq!(dirs(under(LONDON, &oneway).unwrap()), (INFRA_PAINT, INFRA_NONE));
    assert!(under(LONDON, &left).unwrap().has3(W3_LEFT_HAND));
    assert!(!under(PARIS, &left).unwrap().has3(W3_LEFT_HAND));
}

#[test]
fn england_and_wales_rights_of_way() {
    // Sunnyside Passage, Wimbledon: a public footpath. No bikes, pushing included.
    let footpath = [("highway", "footway"), ("designation", "public_footpath"), ("surface", "asphalt")];
    assert!(under(Rules::default(), &footpath).unwrap().has(W_BIKE));
    let w = under(LONDON, &footpath).unwrap();
    assert!(!w.has(W_BIKE) && w.has(W_FOOT));
    // A bridleway drawn as a footway may be ridden, not just pushed.
    let bridleway = [("highway", "footway"), ("designation", "public_bridleway")];
    let pushed = under(Rules::default(), &bridleway).unwrap();
    let ridden = under(LONDON, &bridleway).unwrap();
    assert!(
        ridden.has(W_BIKE) && ridden.bike_speed_fwd > pushed.bike_speed_fwd,
        "{} {}",
        ridden.bike_speed_fwd,
        pushed.bike_speed_fwd
    );
    // A way's own tags win.
    let allowed = [("highway", "footway"), ("designation", "public_footpath"), ("bicycle", "yes")];
    assert!(under(LONDON, &allowed).unwrap().has(W_BIKE));
    let closed = [("highway", "bridleway"), ("designation", "public_bridleway"), ("bicycle", "no")];
    assert!(!under(LONDON, &closed).unwrap().has(W_BIKE));
    // Scotland has a right of access: no designation rules there.
    let scotland = Rules {
        left_hand: true,
        defaults: Defaults::Standard,
        one_way_tracks: TrackHabit::BySide,
    };
    assert!(under(scotland, &footpath).unwrap().has(W_BIKE));
}

#[test]
fn japans_cycleways_are_for_bikes() {
    // Komazawa Olympic Park's cycle course.
    let course = [("highway", "cycleway"), ("bicycle", "designated")];
    assert!(under(Rules::default(), &course).unwrap().has(W_FOOT));
    let w = under(TOKYO, &course).unwrap();
    assert!(w.has(W_BIKE) && !w.has(W_FOOT));
    let shared = [("highway", "cycleway"), ("foot", "designated")];
    assert!(under(TOKYO, &shared).unwrap().has(W_FOOT));
    // A footway with bikes allowed is the shared kind.
    let sidewalk = [("highway", "footway"), ("bicycle", "yes")];
    let w = under(TOKYO, &sidewalk).unwrap();
    assert!(w.has(W_FOOT) && w.has(W_BIKE));
}

#[test]
fn trunks_are_expressways_where_the_country_says_so() {
    let trunk = [("highway", "trunk")];
    let w = under(Rules::default(), &trunk).unwrap();
    assert!(w.has(W_BIKE) && w.has(W_FOOT));
    let closed = under(PARIS, &trunk).unwrap();
    assert!(!closed.has(W_BIKE | W_FOOT) && closed.has3(W3_CLOSED), "retained as a closed junction arm");
    let lane = [("highway", "trunk"), ("cycleway:right", "lane")];
    let w = under(PARIS, &lane).unwrap();
    assert!(w.has(W_BIKE) && !w.has(W_FOOT));
    let sidewalk = [("highway", "trunk_link"), ("sidewalk", "both")];
    let w = under(PARIS, &sidewalk).unwrap();
    assert!(!w.has(W_BIKE) && w.has(W_FOOT));
    let tagged = [("highway", "trunk"), ("bicycle", "yes")];
    assert!(under(PARIS, &tagged).unwrap().has(W_BIKE));
}

#[test]
fn mtb_scale_clamps_without_overflow() {
    for (raw, expected) in [("0", 1u8), ("1", 2), ("6", 7), ("14", 15), ("20", 15), ("255", 15), ("255+", 15)] {
        let tags = [("highway", "path"), ("mtb:scale", raw)];
        let w = under(Rules::default(), &tags).unwrap();
        assert_eq!(w.mtb, expected, "mtb:scale={raw}");
        let (hot, cold) = sidewinder_core::graph::split_way(&w, &[0, 0], b"");
        assert_eq!(hot.to_way_info(cold).mtb, w.mtb, "lossless HotWay round-trip for mtb:scale={raw}");
    }
}

#[test]
fn car_free_and_bus_bike_streets_are_flagged_and_priced_as_quiet() {
    use sidewinder_core::graph::{WF_BUS_BIKE, WF_CAR_FREE};
    let date = crate::conditional::Date::parse("2026-12-09").unwrap();
    // Bike-and-bus-only living street (e.g. a transit/bike mall): flagged WF_CAR_FREE | WF_BUS_BIKE,
    // rides up to maxspeed (10 mph) rather than living_street's 12 km/h default, QUIET level.
    let mall = way(&[
        ("highway", "living_street"),
        ("bicycle", "designated"),
        ("motor_vehicle", "no"),
        ("motorcar", "no"),
        ("bus", "yes"),
        ("busway", "lane"),
        ("cycleway", "share_busway"),
        ("maxspeed", "10 mph"),
    ]);
    assert_eq!(car_free_flags(&mall), WF_CAR_FREE | WF_BUS_BIKE);
    let (info, _) = way_info(&mall, 1, &mut |_| 0).unwrap();
    assert_eq!(way_flags_in(&mall, Rules::default(), &info), WF_CAR_FREE | WF_BUS_BIKE);
    assert_eq!(info.level, QUIET);
    assert!((info.bike_speed_fwd - 16.09344).abs() < 0.05, "{}", info.bike_speed_fwd);
    assert!(info.bike_priority >= 1.2, "{}", info.bike_priority);

    // Car-free arterial shared with transit (e.g. 4-lane secondary with bus/taxi/bike only):
    // QUIET level and priority >= 1.2 even though 4-lane secondary would otherwise be BUSY and 0.8.
    let transit_corridor = way(&[
        ("highway", "secondary"),
        ("lanes", "4"),
        ("motor_vehicle", "no"),
        ("bus", "yes"),
        ("taxi", "yes"),
        ("bicycle", "yes"),
        ("maxspeed", "50"),
    ]);
    assert_eq!(car_free_flags(&transit_corridor), WF_CAR_FREE | WF_BUS_BIKE);
    let (info, _) = way_info(&transit_corridor, 2, &mut |_| 0).unwrap();
    assert_eq!(info.level, QUIET);
    assert!(info.bike_priority >= 1.2, "{}", info.bike_priority);

    // Pure car-free designated street gets WF_CAR_FREE only and VERY_NICE (1.3) base priority.
    let pure = way(&[("highway", "secondary"), ("motor_vehicle", "no"), ("bicycle", "designated")]);
    assert_eq!(car_free_flags(&pure), WF_CAR_FREE);
    let (info, _) = way_info(&pure, 3, &mut |_| 0).unwrap();
    assert_eq!(info.level, QUIET);
    assert!((info.bike_priority - 1.3).abs() < 1e-6, "{}", info.bike_priority);

    // Directional busway:* tag marks transit sharing.
    let dir_bus = way(&[("highway", "tertiary"), ("motor_vehicle", "no"), ("busway:both", "lane")]);
    assert_eq!(car_free_flags(&dir_bus), WF_CAR_FREE | WF_BUS_BIKE);

    // Low-speed highway=busway with bicycle access is car-free + bus-bike; without bicycle access
    // or posted above 50 km/h (fast BRT busway) is not.
    let open_busway = way(&[("highway", "busway"), ("bicycle", "yes")]);
    assert_eq!(car_free_flags(&open_busway), WF_CAR_FREE | WF_BUS_BIKE);
    let urban_busway = way(&[("highway", "busway"), ("bicycle", "yes"), ("maxspeed", "30 mph")]);
    assert_eq!(car_free_flags(&urban_busway), WF_CAR_FREE | WF_BUS_BIKE);
    let fast_brt_mph = way(&[("highway", "busway"), ("bicycle", "yes"), ("maxspeed", "35 mph")]);
    assert_eq!(car_free_flags(&fast_brt_mph), 0);
    let fast_brt_kmh = way(&[("highway", "busway"), ("bicycle", "yes"), ("maxspeed", "60")]);
    assert_eq!(car_free_flags(&fast_brt_kmh), 0);
    let closed_busway = way(&[("highway", "busway")]);
    assert_eq!(car_free_flags(&closed_busway), 0);

    // optional_sidepath on a car-free street keeps its 0.8 discourage priority.
    let opt_sp = way(&[("highway", "tertiary"), ("motor_vehicle", "no"), ("bicycle", "optional_sidepath")]);
    assert_eq!(car_free_flags(&opt_sp), WF_CAR_FREE);
    assert!((bike_priority(&opt_sp) - 0.8).abs() < 1e-6, "{}", bike_priority(&opt_sp));

    // Negative cases: general traffic still permitted, contraflow bus lane on a 4-lane street,
    // destination access, motorcar=yes override, impassable/area/dismount/use_sidepath, non-streets.
    for non_car_free in [
        &[
            ("highway", "tertiary"),
            ("lanes", "4"),
            ("maxspeed", "25 mph"),
            ("busway", "opposite_lane"),
            ("cycleway:left", "opposite_share_busway"),
        ][..],
        &[("highway", "secondary"), ("motor_vehicle", "no"), ("motorcar", "yes")],
        &[("highway", "residential"), ("motor_vehicle", "destination")],
        &[("highway", "tertiary"), ("motor_vehicle", "no"), ("impassable", "yes")],
        &[("highway", "tertiary"), ("motor_vehicle", "no"), ("status", "impassable")],
        &[("highway", "living_street"), ("motor_vehicle", "no"), ("area", "yes")],
        &[("highway", "tertiary"), ("motor_vehicle", "no"), ("bicycle", "dismount")],
        &[("highway", "tertiary"), ("motor_vehicle", "no"), ("bicycle", "use_sidepath")],
        &[("highway", "service"), ("motor_vehicle", "no")],
        &[("highway", "motorway"), ("motor_vehicle", "no"), ("bicycle", "yes")],
        &[("highway", "trunk"), ("motor_vehicle", "no"), ("bicycle", "yes")],
        &[("highway", "path"), ("motor_vehicle", "no"), ("bicycle", "designated")],
        &[("highway", "cycleway"), ("motor_vehicle", "no")],
    ] {
        assert_eq!(car_free_flags(&way(non_car_free)), 0, "{non_car_free:?}");
    }

    // Dated bike closure clears W_BIKE (while foot remains open), so way_flags_in clears car-free flags too.
    let closed_today = way(&[
        ("highway", "tertiary"),
        ("motor_vehicle", "no"),
        ("foot", "yes"),
        ("bicycle:conditional", "no @ (2026-12-01-2026-12-31)"),
    ]);
    let (closed_info, _) = way_info_on(&closed_today, 4, date, &mut |_| 0).unwrap();
    assert!(!closed_info.has(W_BIKE));
    assert_eq!(way_flags_in(&closed_today, Rules::default(), &closed_info), 0);
}

#[test]
fn living_street_bike_speed_upgrades_only_when_designated() {
    let plain = way(&[("highway", "living_street")]);
    assert_eq!(bike_speed(&plain, false), (12.0, 12.0));
    let yes_only = way(&[("highway", "living_street"), ("bicycle", "yes")]);
    assert_eq!(bike_speed(&yes_only, false), (12.0, 12.0));
    let designated = way(&[("highway", "living_street"), ("bicycle", "designated")]);
    assert_eq!(bike_speed(&designated, false), (18.0, 18.0));
    let capped = way(&[("highway", "living_street"), ("bicycle", "designated"), ("maxspeed", "10 mph")]);
    assert!((bike_speed(&capped, false).0 - 16.09344).abs() < 0.05);
    let cobble = way(&[("highway", "living_street"), ("bicycle", "designated"), ("surface", "cobblestone")]);
    assert_eq!(bike_speed(&cobble, false), (8.0, 8.0));
}
