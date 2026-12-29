use super::*;
use crate::cost;
use crate::cost::Metric;
use serde_json::json;

fn builtin(name: &str) -> Params {
    Params::builtin(name, None).unwrap()
}

fn on(start: &str, prefs: Value) -> Params {
    let base = builtin(start);
    Preferences::from_value(Mode::of(&base), &prefs).unwrap().apply(&base, start).unwrap()
}

#[test]
fn no_preferences_is_the_start() {
    for name in [
        "safer",
        "direct",
        "explore",
        "scofflaw",
        "bike-blank",
        "walk-chill",
        "walk-direct",
        "walk-explore",
        "walk-blank",
        "car",
        "car-no-highways",
        "car-fewer-turns",
        "car-blank",
    ] {
        let base = builtin(name);
        let same = Preferences::none(Mode::of(&base)).apply(&base, name).unwrap();
        assert_eq!(serde_json::to_value(&same).unwrap(), serde_json::to_value(&base).unwrap(), "{name}");
        assert!(!same.custom, "{name}");
        assert_eq!(cost::lowering(&base, &same, false), Some(1.0), "{name}");
        assert_eq!(cost::lowering(&base, &same, true), Some(1.0), "{name}");
    }
}

/// v2's built-ins with no preferences are v1's models exactly, with every
/// combination of modifiers, so v2 shares v1's cached metrics and estimates.
#[test]
fn builtins_are_v1s_models() {
    for (mode, v2, v1) in [
        ("bike", "safer", "calm"),
        ("bike", "direct", "direct"),
        ("bike", "explore", "wander"),
        ("bike", "scofflaw", "alleycat"),
        ("walk", "chill", "calm"),
        ("walk", "direct", "direct"),
        ("walk", "explore", "wander"),
    ] {
        for bits in 0..8u8 {
            let (new_rider, cargo, step_free) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            let r = resolve(
                mode,
                Some(v2),
                None,
                Modifiers {
                    new_rider,
                    cargo,
                    step_free,
                    ..Default::default()
                },
            )
            .unwrap();
            let v1_mode = if mode == "walk" { "foot" } else { "bike" };
            let old = Params::for_request(v1_mode, v1, new_rider, cargo, "any", step_free, false).unwrap();
            assert_eq!(
                serde_json::to_value(&r.params).unwrap(),
                serde_json::to_value(&old).unwrap(),
                "{mode} {v2} {bits}"
            );
            assert!(!r.params.custom);
        }
    }
    // The hills preference is v1's setting: 0.2 is a bike's avoid, 5 seek.
    for (d, v1) in [(0.2, "avoid"), (5.0, "seek")] {
        let r = resolve("bike", Some("safer"), Some(&json!({"hills": d})), Modifiers::default()).unwrap();
        let old = Params::for_request("bike", "calm", false, false, v1, false, false).unwrap();
        assert_eq!(serde_json::to_value(&r.params).unwrap(), serde_json::to_value(&old).unwrap(), "{v1}");
        assert!(!r.params.custom, "a built-in with a hill setting, as v1's");
    }
    let walk = resolve("walk", Some("chill"), Some(&json!({"hills": 0.45})), Modifiers::default()).unwrap();
    let old = Params::for_request("foot", "calm", false, false, "avoid", false, false).unwrap();
    assert_eq!(walk.params.hills, "avoid");
    assert!((walk.params.hills_strength - old.hills_strength).abs() < 0.01, "0.45 is a walk's avoid");
    // The default profile by mode.
    assert_eq!(resolve("bike", None, None, Modifiers::default()).unwrap().start, "safer");
    assert_eq!(resolve("walk", None, None, Modifiers::default()).unwrap().start, "chill");
    assert_eq!(resolve("car", None, None, Modifiers::default()).unwrap().start, "fastest");
}

#[test]
fn preferences_are_checked_in_a_riders_words() {
    let bad = |mode: Mode, v: Value| Preferences::from_value(mode, &v).unwrap_err();
    assert_eq!(bad(Mode::Bike, json!({"park": 1.5})), "There's no preference called park.");
    assert_eq!(bad(Mode::Bike, json!({"sidewalks": 2})), "sidewalks is a walking preference.");
    assert_eq!(bad(Mode::Bike, json!({"tolls": 2})), "tolls is a driving preference.");
    assert_eq!(bad(Mode::Bike, json!({"motorways": 2})), "motorways is a driving preference.");
    assert_eq!(bad(Mode::Walk, json!({"turns": 2})), "turns is a bike and driving preference.");
    assert_eq!(bad(Mode::Walk, json!({"fastRoads": 2})), "fastRoads is a bike preference.");
    assert_eq!(bad(Mode::Walk, json!({"ferries": 2})), "ferries is a driving preference.");
    assert_eq!(bad(Mode::Car, json!({"parks": 2})), "parks is a bike and walking preference.");
    assert_eq!(bad(Mode::Car, json!({"sidewalks": 2})), "sidewalks is a walking preference.");
    assert_eq!(bad(Mode::Car, json!({"cycleways": 2})), "cycleways is a bike preference.");
    assert_eq!(bad(Mode::Car, json!({"tolls": 9})), "tolls is a number from 0.2 to 5.");
    assert_eq!(bad(Mode::Bike, json!({"parks": 6})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(Mode::Bike, json!({"parks": 0.1})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(Mode::Bike, json!({"parks": null})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(Mode::Bike, json!({"parks": "2"})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(Mode::Bike, json!([1])), "preferences is an object of numbers, like {\"parks\": 2}.");
    // The ends are the range's, and rounding to a step isn't an error.
    let p = Preferences::from_value(Mode::Bike, &json!({"parks": 0.2, "busy": 5, "vibrant": 1.52})).unwrap();
    assert_eq!((p.step("parks"), p.step("busy"), p.step("vibrant")), (-16, 16, 4));
    assert!((p.get("vibrant") - 1.4953).abs() < 1e-3);
    assert_eq!(p.echo()["vibrant"], json!(1.495));
    assert_eq!(p.echo()["parks"], json!(0.2));
    assert_eq!(p.echo()["busy"], json!(5.0));
    // Only canonical preference names are echoed (no deprecated `lively` duplicate).
    assert!(p.echo().get("lively").is_none());
    assert_eq!(p.echo().as_object().unwrap().len(), 23);
    assert_eq!(Preferences::none(Mode::Walk).echo().as_object().unwrap().len(), 21);
    assert_eq!(Preferences::none(Mode::Car).echo().as_object().unwrap().len(), 11);
    // The echo, sent back, is the same profile.
    assert_eq!(Preferences::from_value(Mode::Bike, &p.echo()).unwrap(), p);
    let car_p = Preferences::from_value(Mode::Car, &json!({"motorways": 0.2, "tolls": 0.5, "detour": 2})).unwrap();
    assert_eq!(Preferences::from_value(Mode::Car, &car_p.echo()).unwrap(), car_p);
    // An id over the mode, the start and the rounded values.
    assert_eq!(
        p.id("safer"),
        Preferences::from_value(Mode::Bike, &json!({"parks": 0.2, "busy": 5, "vibrant": 1.5}))
            .unwrap()
            .id("safer")
    );
    assert_ne!(p.id("safer"), p.id("blank"));
    assert_ne!(Preferences::none(Mode::Bike).id("direct"), Preferences::none(Mode::Walk).id("direct"));
    assert_ne!(Preferences::none(Mode::Car).id("blank"), Preferences::none(Mode::Bike).id("blank"));
    assert_ne!(Preferences::none(Mode::Car).id("blank"), Preferences::none(Mode::Walk).id("blank"));
    assert_ne!(Preferences::none(Mode::Car).id("fastest"), Preferences::none(Mode::Bike).id("fastest"));
    assert!(p.id("safer").starts_with("p2-") && p.id("safer").len() == 19);
    assert!(car_p.id("blank").starts_with("p2-") && car_p.id("blank").len() == 19);
}

/// `lively`, vibrant's name before 1.2.0, still sets it; both sent must
/// agree; and a profile keeps the id it had under the old name.
#[test]
fn vibrant_by_its_old_name() {
    let by = |mode: Mode, v: Value| Preferences::from_value(mode, &v);
    let new = by(Mode::Walk, json!({"vibrant": 5, "parks": 0.5})).unwrap();
    assert_eq!(by(Mode::Walk, json!({"lively": 5, "parks": 0.5})).unwrap(), new);
    assert_eq!(by(Mode::Walk, json!({"lively": 5, "vibrant": 5.0, "parks": 0.5})).unwrap(), new);
    assert_eq!(
        by(Mode::Walk, json!({"lively": 4.9, "vibrant": 5, "parks": 0.5})).unwrap(),
        new,
        "the same step"
    );
    assert_eq!(
        by(Mode::Bike, json!({"vibrant": 2, "lively": 3})).unwrap_err(),
        "lively is the old name of vibrant, and they differ (3 and 2): send vibrant alone."
    );
    assert_eq!(by(Mode::Bike, json!({"lively": 9})).unwrap_err(), "lively is a number from 0.2 to 5.");
    // Ids from 1.1.2, when the preference was called lively.
    assert_eq!(new.id("walk-explore"), "p2-1f3a873ae546da18");
    assert_eq!(by(Mode::Bike, json!({"vibrant": 3})).unwrap().id("safer"), "p2-d27c491054d0e5bb");
    assert!(crate::preferences::is_name("lively") && crate::preferences::is_name("vibrant"));
    assert!(crate::preferences::is_name("tolls") && crate::preferences::is_name("ferries") && crate::preferences::is_name("motorways"));
}

#[test]
fn starts_and_refusals() {
    let err = |mode: &str, profile: &str, prefs: Value| resolve(mode, Some(profile), Some(&prefs), Modifiers::default()).unwrap_err();
    assert_eq!(err("bike", "chill", json!({})), "There's no profile called chill for bikes.");
    assert_eq!(err("walk", "safer", json!({})), "There's no profile called safer for walks.");
    assert_eq!(err("car", "safer", json!({})), "There's no profile called safer for drives.");
    assert_eq!(err("boat", "safer", json!({})), "There's no boat mode.");
    assert_eq!(err("bike", "scofflaw", json!({"parks": 2})), "Scofflaw takes only hills and alleys.");
    assert_eq!(err("car", "fastest", json!({"parks": 2})), "parks is a bike and walking preference.");
    assert_eq!(
        err("car", "fastest", json!({"turns": 2})),
        "Fastest doesn't price turns, so there's nothing to turn up or down. Start from blank to set turns."
    );
    assert_eq!(
        err("car", "fastest", json!({"detour": 2})),
        "Fastest doesn't price detour, so there's nothing to turn up or down. Start from blank to set detour."
    );
    assert_eq!(
        err("car", "no-highways", json!({"turns": 0.5})),
        "Avoid highways doesn't price turns, so there's nothing to turn up or down. Start from blank to set turns."
    );
    assert_eq!(
        err("car", "fewer-turns", json!({"detour": 0.5})),
        "Fewer turns doesn't price detour, so there's nothing to turn up or down. Start from blank to set detour."
    );
    // Car blank and fewer-turns accept turns; car blank accepts detour.
    let car_blank = resolve("car", Some("blank"), Some(&json!({"turns": 0.5, "detour": 0.5})), Modifiers::default()).unwrap();
    assert!(car_blank.params.custom);
    assert!((car_blank.params.car_turn_extra - 20.0).abs() < 0.5);
    assert!((car_blank.params.distance_influence - 40.0).abs() < 1.0);
    let fewer = resolve("car", Some("fewer-turns"), Some(&json!({"turns": 0.5})), Modifiers::default()).unwrap();
    assert!(fewer.params.custom);
    assert!((fewer.params.car_turn_per_km - 11.0).abs() < 0.3);
    assert!((fewer.params.car_turn_max - 600.0).abs() < 15.0);
    assert!(resolve("car", Some("fastest"), Some(&json!({"turns": 1, "detour": 1})), Modifiers::default()).is_ok());
    assert_eq!(
        err("bike", "direct", json!({"crossings": 2})),
        "Direct doesn't price crossings, so there's nothing to turn up or down. Start from blank to set crossings."
    );
    // Explore has priced turns since 1.5.0, so it takes them: half as
    // many turns is its 6 s doubled.
    let explore = resolve("bike", Some("explore"), Some(&json!({"turns": 0.5})), Modifiers::default()).unwrap();
    assert!((explore.params.right - 12.0).abs() < 0.2 && explore.params.right == explore.params.left);
    // At 1 they're the start's own, and fine.
    assert!(resolve("bike", Some("direct"), Some(&json!({"crossings": 1})), Modifiers::default()).is_ok());
    // Scofflaw as it is is fine.
    assert!(resolve("bike", Some("scofflaw"), Some(&json!({})), Modifiers::default()).is_ok());
}

/// Each built-in as dials on blank gets the prices it was read from
/// (with every preference "up is more of it").
#[test]
fn blank_reaches_the_builtins_prices() {
    let safer = builtin("safer");
    let from_blank = on("bike-blank", json!({"crossings": 0.5, "turns": 0.3125, "detour": 0.5, "busy": 0.4}));
    // 0.5 and 0.3125 round to their steps: within a step (10.6%).
    for (got, want) in [
        (from_blank.cross_busy, safer.cross_busy),
        (from_blank.left_across_busy, safer.left_across_busy),
        (from_blank.enter_busy, safer.enter_busy),
        (from_blank.through_busy, safer.through_busy),
        (from_blank.right, safer.right),
        (from_blank.distance_influence, safer.distance_influence),
        (from_blank.busy_factor, safer.busy_factor),
    ] {
        assert!((got / want - 1.0).abs() < 0.06, "{got} against {want}");
    }
    // Direct's walk is blank on foot with Direct's street table.
    let walk = on("walk-blank", json!({}));
    let direct = builtin("walk-direct");
    assert_eq!(walk.cross_busy, direct.cross_busy);
    assert_eq!(walk.distance_influence, direct.distance_influence);
    assert_eq!(walk.absent_side_factor, direct.absent_side_factor);
    // Sidewalks scale a missing sidewalk's extra cost.
    assert!((on("walk-blank", json!({"sidewalks": 0.2})).absent_side_factor - 1.1).abs() < 1e-5);
    assert!((on("walk-blank", json!({"sidewalks": 5})).absent_side_factor - 3.5).abs() < 1e-5);
    // The detour cap: blank's scales; Direct gets Safer's only when tightened.
    let loose = on("bike-blank", json!({"detour": 5}));
    assert!((loose.detour_cap - 6.0).abs() < 1e-4 && (loose.detour_extra_m - 125_000.0).abs() < 1.0);
    assert_eq!(on("direct", json!({"detour": 2})).detour_cap, 0.0);
    assert!(on("direct", json!({"detour": 0.5})).detour_cap > 1.0);
    // Road types: the classes they name, the alley apart from service.
    let roads = on("bike-blank", json!({"primary": 0.2, "alleys": 5, "cycleways": 2}));
    assert!((roads.class_dials[RoadClass::Primary as usize] - 0.2).abs() < 1e-6);
    assert!((roads.class_dials[RoadClass::Trunk as usize] - 0.2).abs() < 1e-6);
    assert_eq!(roads.class_dials[RoadClass::Service as usize], 1.0);
    assert!((roads.class_dials[ALLEY] - 5.0).abs() < 1e-5);
    assert_eq!(roads.class_dials[RoadClass::Footway as usize], 1.0);
    let walk_paths = on("walk-blank", json!({"paths": 2}));
    assert!(walk_paths.class_dials[RoadClass::Cycleway as usize] > 1.9, "a cycleway is a path to a walker");
}

#[test]
fn hills_map_to_the_setting() {
    assert_eq!(hills(1.0), ("any", 1.0));
    let (h, s) = hills(0.2);
    assert_eq!(h, "avoid");
    assert!((s - 2.0).abs() < 1e-5);
    let (h, s) = hills(step_value(-8));
    assert_eq!(h, "avoid");
    assert!((s - 1.0).abs() < 1e-5);
    let (h, s) = hills(5.0);
    assert_eq!(h, "seek");
    assert!((s - 1.0).abs() < 1e-5);
}

/// Streets of every class, level, speed, lanes, priority, flags, climb and
/// area mix the preferences touch, from a fixed pseudo-random sequence.
fn mixed_streets() -> crate::graph::Graph {
    use crate::graph::{
        AREA_BUSY, AREA_PARK, AREA_VIBRANT, NO_WIDTH, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_BRIDGE, W_FERRY, W_ROUNDABOUT, W_TUNNEL, W2_AREA, W2_CROSSING,
        W2_CROSSING_MARKED, W2_CROSSING_SIGNALS, W2_CROSSING_UNMARKED, W2_LIT, W2_SIDEWALK, W3_ALLEY, W3_FOOTWAY, W3_LEFT_HAND, W3_PEDESTRIAN,
    };
    use crate::kinds::{BUSY, Climb, INFRA_NONE, INFRA_PROTECTED, MODERATE, N_CROSSING_UNMARKED, N_SIGNALS, QUIET};
    let n = 600usize;
    let nodes: Vec<[i32; 2]> = (0..=n as i32).map(|i| [i * 900 + (i % 7) * 130, (i % 11) * 410]).collect();
    let mut net = crate::test_support::Network::new(&nodes);
    let mut seed = 0x2545_f491_u32;
    let mut next = |k: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % k
    };
    let classes = [
        RoadClass::Residential,
        RoadClass::Primary,
        RoadClass::Trunk,
        RoadClass::Secondary,
        RoadClass::Tertiary,
        RoadClass::Cycleway,
        RoadClass::Footway,
        RoadClass::Path,
        RoadClass::Service,
        RoadClass::LivingStreet,
        RoadClass::Pedestrian,
        RoadClass::Unclassified,
        RoadClass::Steps,
        RoadClass::Track,
    ];
    for i in 0..n as u32 {
        let s = net.edge(i, i + 1);
        s.way.road_class = classes[next(classes.len() as u32) as usize] as u8;
        s.way.level = [QUIET, MODERATE, BUSY][next(3) as usize];
        s.way.bike_priority = [0.5, 0.8, 1.0, 1.2, 1.5][next(5) as usize];
        let v = [6.0, 12.0, 18.0][next(3) as usize];
        (s.way.bike_speed_fwd, s.way.bike_speed_bwd) = (v, v);
        let ms = [f32::NAN, 30.0, 50.0, 70.0][next(4) as usize];
        (s.way.maxspeed_fwd, s.way.maxspeed_bwd) = (ms, ms);
        s.way.lanes = [0, 2, 4][next(3) as usize];
        s.way.bike_net = [0, 2, 3][next(3) as usize];
        s.way.foot_net = next(2) as u8;
        s.way.foot_priority = [6, 10, 12, 15][next(4) as usize];
        s.way.smoothness = [0, 1, 2, 4][next(4) as usize];
        s.way.mtb = [0, 1, 2][next(3) as usize];
        s.way.max_width = [NO_WIDTH, 12, 25][next(3) as usize];
        if s.way.road_class == RoadClass::Service as u8 && next(2) == 0 {
            s.way.flags3 |= W3_ALLEY;
        }
        if s.way.road_class == RoadClass::Footway as u8 && next(2) == 0 {
            s.way.flags3 |= W3_FOOTWAY;
        }
        if s.way.road_class == RoadClass::Pedestrian as u8 && next(2) == 0 {
            s.way.flags3 |= W3_PEDESTRIAN;
        }
        if next(6) == 0 {
            s.way.flags3 |= W3_LEFT_HAND;
        }
        if next(8) == 0 {
            s.way.infra = INFRA_PROTECTED;
        }
        if next(24) == 0 {
            s.way.road_class = RoadClass::Other as u8;
            s.way.level = QUIET;
            s.way.infra = INFRA_NONE;
            s.way.bike_priority = 0.8;
            s.way.foot_priority = 10;
            s.way.bike_net = 0;
            s.way.bike_speed_fwd = if next(2) == 0 { f32::NAN } else { 60.0 };
            s.way.bike_speed_bwd = 0.0;
            s.way.flags |= W_FERRY;
        } else {
            if next(10) == 0 {
                s.way.flags |= W_TUNNEL;
            }
            if next(10) == 0 {
                s.way.flags |= W_BRIDGE;
            }
            if next(12) == 0 {
                s.way.flags |= W_ROUNDABOUT;
            }
            let slope = [-16.0f32, -5.0, 0.0, 3.0, 5.0, 7.0, 10.0, 16.0][next(8) as usize];
            s.climb = Climb {
                up: slope.max(0.0),
                down: (-slope).max(0.0),
                avg_slope: slope,
                max_up_fwd: [0.0, 6.0, 12.0][next(3) as usize],
                max_up_bwd: [0.0, 6.0, 12.0][next(3) as usize],
            };
        }
        s.way.flags2 = [
            0,
            W2_SIDEWALK,
            W2_CROSSING | W2_CROSSING_MARKED,
            W2_CROSSING | W2_CROSSING_UNMARKED,
            W2_CROSSING | W2_CROSSING_SIGNALS,
            W2_SIDEWALK | W2_CROSSING | W2_CROSSING_UNMARKED,
            W2_AREA,
        ][next(7) as usize];
        if next(5) == 0 {
            s.way.flags2 |= W2_LIT;
        }
        s.area = [
            0,
            AREA_PARK,
            AREA_VIBRANT,
            AREA_BUSY,
            AREA_PARK | AREA_VIBRANT,
            AREA_VIBRANT | AREA_BUSY,
            AREA_PARK | AREA_BUSY,
        ][next(7) as usize];
        if i > 4 && next(10) == 0 {
            net.flags[i as usize] |= N_CROSSING_UNMARKED;
        }
        if i > 4 && next(12) == 0 {
            net.flags[i as usize] |= N_SIGNALS;
        }
    }
    // Guarantee at least one co-occurring sidewalk + unmarked crossing flanked
    // by quiet streets so `quiet_unmarked_crossings` spares the 0.4 cut there.
    for idx in [1usize, 3] {
        let w = &mut net.streets[idx].way;
        w.road_class = RoadClass::Residential as u8;
        w.level = QUIET;
        w.flags = W_BIKE | W_BIKE_FWD | W_BIKE_BWD;
        w.flags2 = 0;
        w.infra = INFRA_NONE;
    }
    {
        let w = &mut net.streets[2].way;
        w.road_class = RoadClass::Footway as u8;
        w.level = QUIET;
        w.flags = W_BIKE | W_BIKE_FWD | W_BIKE_BWD;
        w.flags2 = W2_SIDEWALK | W2_CROSSING | W2_CROSSING_UNMARKED;
        w.infra = INFRA_NONE;
    }
    net.flags[2] = 0;
    net.flags[3] = 0;
    let mut g = net.build();
    // Attach varied CarWay rows (including motorways, tolls, ferries, and
    // co-occurring toll + ferry ways up to MAX_KMH) for car lowering checks.
    let mut car_ways = Vec::with_capacity(g.n_ways());
    let mut ways: Vec<_> = g.ways_iter().collect();
    for (idx, w) in ways.iter_mut().enumerate() {
        if idx >= 10 && idx % 13 == 0 {
            w.road_class = RoadClass::Motorway as u8;
            w.flags &= !(W_BIKE | W_BIKE_FWD | W_BIKE_BWD);
            w.foot = 0;
        }
        let speed = match idx % 6 {
            0 => 30,
            1 => 50,
            2 => 80,
            3 => 100,
            4 => 130,
            _ => 150,
        };
        let flags = match idx % 7 {
            0 => crate::car::CAR_TOLL,
            1 => crate::car::CAR_FERRY,
            2 => crate::car::CAR_TOLL | crate::car::CAR_FERRY,
            _ => 0,
        };
        car_ways.push(crate::car::CarWay {
            fwd: speed,
            bwd: speed,
            flags,
            _pad: 0,
        });
    }
    g.set_v4_ways(ways.leak());
    g.car_ways = car_ways.leak();
    g
}

/// The claim itself, at the dials' ends: every custom weight and turn is at
/// least the bounding model's divided by λ (`cost::lowering`), on every
/// kind of stretch, for one preference at a time at 0.2 and at 5, on blank
/// and on each template, and for every preference at an end together.
#[test]
fn lambda_bounds_every_weight_at_the_dial_ends() {
    let g = mixed_streets();
    let mut cases: Vec<(&str, &str, Value)> = Vec::new();
    for (start, model) in [
        ("bike-blank", "bike-blank"),
        ("safer", "safer"),
        ("direct", "direct"),
        ("explore", "explore"),
        ("walk-blank", "walk-blank"),
        ("walk-chill", "walk-chill"),
        ("walk-direct", "walk-direct"),
        ("walk-explore", "walk-explore"),
        ("car", "car"),
        ("car-no-highways", "car-no-highways"),
        ("car-fewer-turns", "car-fewer-turns"),
        ("car-blank", "car-blank"),
    ] {
        let mode = Mode::of(&builtin(model));
        for name in Preferences::none(mode).names() {
            for end in [LOW, HIGH] {
                cases.push((start, model, json!({ *name: end })));
            }
        }
        // Every preference the start prices, at an end together.
        let priced: Vec<&str> = Preferences::none(mode)
            .names()
            .iter()
            .copied()
            .filter(|n| {
                Preferences::from_value(mode, &json!({ *n: HIGH }))
                    .unwrap()
                    .apply(&builtin(model), start)
                    .is_ok()
            })
            .collect();
        for end in [LOW, HIGH] {
            let all: Map<String, Value> = priced.iter().map(|n| (n.to_string(), json!(end))).collect();
            cases.push((start, model, Value::Object(all)));
        }
    }
    // And against another model's weights: blank on foot under Direct's walk,
    // and every car profile under base `car`.
    let mut checked = 0;
    for (start, model, prefs) in cases {
        let base = builtin(model);
        let mode = Mode::of(&base);
        let Ok(t) = Preferences::from_value(mode, &prefs).unwrap().apply(&base, start) else {
            continue; // a preference the start doesn't price
        };
        let mut bounds = vec![base.clone()];
        if model == "walk-blank" {
            bounds.push(builtin("walk-direct"));
        }
        if mode == Mode::Car && model != "car" {
            bounds.push(builtin("car"));
        }
        for s in bounds {
            let l = cost::lowering(&s, &t, false).unwrap_or_else(|| panic!("{} under {start} {prefs}: no λ", s.rules));
            let lt = cost::lowering(&s, &t, true).unwrap();
            assert!(lt >= l);
            let (ms, mt) = (Metric::lazy(&g, cost::profile_only(&s)), Metric::lazy(&g, t.clone()));
            let (mut worst, mut usable) = (1.0f32, 0);
            for de in 0..g.n_edges() as u32 * 2 {
                let (ws, wt) = (ms.weight(de), mt.weight(de));
                assert_eq!(ws.is_finite(), wt.is_finite(), "{start} {prefs}: {de}");
                if ws.is_finite() {
                    usable += 1;
                    worst = worst.max(ws / wt);
                    assert!(wt * l >= ws * (1.0 - 1e-5), "{start} {prefs} under {}: {de} {ws} {wt} λ {l}", s.rules);
                    let len = g.edge_len((de >> 1) as usize);
                    assert!(
                        wt >= len * mt.min_per_m * (1.0 - 1e-5),
                        "{start} {prefs}: {de} wt={wt} < len*min_per_m={}",
                        len * mt.min_per_m
                    );
                    if mode == Mode::Car {
                        assert_eq!(mt.seconds(de).to_bits(), ms.seconds(de).to_bits(), "car prefs must never alter secs");
                    }
                }
            }
            for e in 0..g.n_edges() as u32 - 1 {
                for (a, b) in [(e * 2, e * 2 + 2), (e * 2 + 3, e * 2 + 1)] {
                    let (ts, tt) = (ms.turn(a, b), mt.turn(a, b));
                    if ts.is_finite() {
                        assert!(tt * lt >= ts * (1.0 - 1e-5), "{start} {prefs}: turn {a}->{b} {ts} {tt} {lt}");
                    }
                }
            }
            assert!(usable > g.n_edges(), "{start}: the fixture must be mostly usable");
            // Not vacuous: one preference that lowers a cost comes near λ.
            // (Hills, sights and the places' vibrant count need a graph's slopes and places.)
            let plain = [
                "motorways",
                "trunks",
                "primary",
                "secondary",
                "tertiary",
                "residential",
                "service",
                "alleys",
                "cycleways",
                "paths",
                "parks",
                "busy",
                "fastRoads",
                "tolls",
                "ferries",
            ];
            if prefs.as_object().unwrap().len() == 1 && s.same_serialized(&base) && plain.iter().any(|n| prefs.get(*n).is_some()) {
                assert!(l == 1.0 || worst > 1.0 + (l - 1.0) * 0.5, "{start} {prefs}: λ {l}, worst ratio {worst}");
            }
            checked += 1;
        }
    }
    assert!(checked > 300, "{checked}");
}

/// Preferences that only raise costs keep the start's bound at full strength.
#[test]
fn raising_preferences_keep_the_starts_bound() {
    let safer = builtin("safer");
    for prefs in [
        json!({"busy": 0.4}),
        json!({"crossings": 0.5}),
        json!({"detour": 0.5}),
        json!({"turns": 0.5}),
        json!({"parks": 0.5, "primary": 0.2, "fastRoads": 0.2}),
    ] {
        let t = on("safer", prefs.clone());
        assert_eq!(cost::lowering(&safer, &t, false), Some(1.0), "{prefs}");
        assert_eq!(cost::lowering(&safer, &t, true), Some(1.0), "{prefs}");
    }
    // Lowering ones divide it, by about their own factor.
    let parks = on("explore", json!({"parks": 1.5}));
    let l = cost::lowering(&builtin("explore"), &parks, false).unwrap();
    assert!((l - parks.park_factor / 2.0).abs() < 1e-4, "{l}");
    // Cheaper crossings leave a continental set alone and divide tiles.
    let easy = on("safer", json!({"crossings": 2}));
    assert_eq!(cost::lowering(&safer, &easy, false), Some(1.0));
    assert!((cost::lowering(&safer, &easy, true).unwrap() - easy.cross_busy.recip() * safer.cross_busy).abs() < 1e-4);
    // Blank on foot rides Direct's walk divided by its street table's most.
    let blank = Params {
        custom: true,
        ..builtin("walk-blank")
    };
    let l = cost::lowering(&builtin("walk-direct"), &blank, false).unwrap();
    assert!((l - 1.0 / 0.6).abs() < 1e-4, "{l}");
    // Exact built-in walking models (`long_leg_weight == 1.0`) also degrade
    // cleanly to a certified cross-rule bound when their own `.w` is absent,
    // while weighted-A* bike built-ins keep their own table.
    let walk_chill_l = cost::lowering(&builtin("walk-direct"), &builtin("walk-chill"), false).expect("walk-direct bounds walk-chill");
    assert!(walk_chill_l.is_finite() && walk_chill_l >= 1.0, "{walk_chill_l}");
    let walk_blank_l = cost::lowering(&builtin("walk-direct"), &builtin("walk-blank"), false).expect("walk-direct bounds walk-blank");
    assert!((walk_blank_l - 1.0 / 0.6).abs() < 1e-4, "{walk_blank_l}");
    assert_eq!(cost::lowering(&builtin("explore"), &builtin("direct"), false), None);
    // Blank by bike reads protected lanes, which Direct and Explore don't: neither
    // bounds it. Safer shares `protected_as_cycleway = true` and bounds blank by
    // folding `busy_grade` rise into the busy traffic factor.
    for s in ["direct", "explore"] {
        assert_eq!(cost::lowering(&builtin(s), &builtin("bike-blank"), false), None, "{s}");
    }
    let safer_blank_l = cost::lowering(&builtin("safer"), &builtin("bike-blank"), false).expect("safer bounds bike-blank");
    assert!(safer_blank_l.is_finite() && safer_blank_l > 1.0, "{safer_blank_l}");
}

/// Cross-pair check, seeded: every built-in model against a few thousand random
/// custom profiles with preferences at the dial ends, on every stretch and
/// turn of the fixture: where `cost::lowering` gives a λ, no estimate made
/// from the built-in's costs (divided by λ, or in `cost::bound`'s form)
/// exceeds the custom profile's true cost.
#[test]
fn every_builtin_bounds_random_custom_profiles_where_it_says_so() {
    let g = mixed_streets();
    let bike_s = ["safer", "direct", "explore", "bike-blank"];
    let walk_s = ["walk-chill", "walk-direct", "walk-explore", "walk-blank"];
    let car_s = ["car", "car-no-highways", "car-fewer-turns", "car-blank"];
    let models: Vec<(Mode, &str, Params)> = bike_s
        .iter()
        .map(|n| (Mode::Bike, *n, cost::profile_only(&builtin(n))))
        .chain(walk_s.iter().map(|n| (Mode::Walk, *n, cost::profile_only(&builtin(n)))))
        .chain(car_s.iter().map(|n| (Mode::Car, *n, cost::profile_only(&builtin(n)))))
        .collect();
    let mut seed = 0x1234_5678_u32;
    let mut next = |k: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % k
    };
    let (mut pairs, mut bounded, mut fails) = (0, 0, Vec::new());
    for trial in 0..3000 {
        let mode = [Mode::Bike, Mode::Walk, Mode::Car][next(3) as usize];
        let starts: &[&str] = match mode {
            Mode::Bike => &["bike-blank", "safer", "direct", "explore"],
            Mode::Walk => &["walk-blank", "walk-chill", "walk-direct", "walk-explore"],
            Mode::Car => &["car", "car-no-highways", "car-fewer-turns", "car-blank"],
        };
        let start = starts[next(starts.len() as u32) as usize];
        let mut prefs = Preferences::none(mode);
        for n in prefs.names() {
            if next(3) == 0 {
                prefs = prefs.with_step(n, [-16, -8, 8, 16][next(4) as usize]);
            }
        }
        let Ok(mut t) = prefs.apply(&builtin(start), start) else { continue };
        if mode == Mode::Car {
            if next(4) == 0 {
                t.car_toll_priority *= AVOID_TOLLS_FACTOR;
            }
            if next(4) == 0 {
                t.car_ferry_priority *= AVOID_FERRIES_FACTOR;
            }
        }
        t.custom = true;
        let mt = Metric::lazy(&g, t.clone());
        for (m_mode, name, s) in &models {
            if *m_mode != mode {
                assert_eq!(cost::lowering(s, &t, false), None, "cross-mode lowering must be None");
                continue;
            }
            pairs += 1;
            let ms = Metric::lazy(&g, s.clone());
            for turns in [false, true] {
                let Some(l) = cost::lowering(s, &t, turns) else { continue };
                let (divide, per_m) = cost::bound(s, &t, turns).unwrap();
                bounded += 1;
                for de in 0..g.n_edges() as u32 * 2 {
                    let (ws, wt) = (ms.weight(de), mt.weight(de));
                    let len = g.edge_len((de >> 1) as usize);
                    if ws.is_finite() && (wt * l < ws * (1.0 - 1e-5) || wt * (1.0 + 1e-5) < ws / divide + per_m * len || wt < len * mt.min_per_m * (1.0 - 1e-5))
                    {
                        fails.push(format!("trial {trial}: {name} under {start} {} at {de}: {ws} {wt} λ {l}", prefs.echo()));
                        break;
                    }
                }
                if turns {
                    for e in 0..g.n_edges() as u32 - 1 {
                        for (a, b) in [(e * 2, e * 2 + 2), (e * 2 + 3, e * 2 + 1)] {
                            let (ts, tt) = (ms.turn(a, b), mt.turn(a, b));
                            if ts.is_finite() && tt * l < ts * (1.0 - 1e-5) {
                                fails.push(format!("trial {trial}: {name} under {start} {}: turn {a}->{b} {ts} {tt} λ {l}", prefs.echo()));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} of {pairs} pairs overestimate: {:?}",
        fails.len(),
        &fails[..fails.len().min(10)]
    );
    assert!(pairs > 8000 && bounded > 2000, "{pairs} pairs, {bounded} bounded");
}

/// Every request v1 could make, said in the new names, resolves to v1's model
/// exactly: every field, and still a built-in. `preferAlleys` is the one
/// exception and isn't here.
#[test]
fn the_new_names_resolve_to_v1s_models() {
    let mut checked = 0;
    for (mode1, mode2, vibes) in [
        (
            "bike",
            "bike",
            &[("calm", "safer"), ("direct", "direct"), ("wander", "explore"), ("alleycat", "scofflaw")][..],
        ),
        ("foot", "walk", &[("calm", "chill"), ("direct", "direct"), ("wander", "explore")][..]),
    ] {
        for &(vibe, profile) in vibes {
            for hills in ["avoid", "any", "seek"] {
                for flags in 0..8 {
                    let (new_rider, cargo, step_free) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                    let old = Params::for_request(mode1, vibe, new_rider, cargo, hills, step_free, false).unwrap();
                    let walk = mode2 == "walk";
                    let prefs = match hills {
                        "avoid" => json!({"hills": if walk { 0.45 } else { 0.2 }}),
                        "seek" => json!({"hills": 5}),
                        _ => json!({}),
                    };
                    let modifiers = Modifiers {
                        new_rider: new_rider && !walk,
                        cargo: cargo && !walk,
                        step_free: step_free && walk,
                        ..Default::default()
                    };
                    let new = resolve(mode2, Some(profile), Some(&prefs), modifiers).unwrap().params;
                    assert_eq!(
                        serde_json::to_value(&old).unwrap(),
                        serde_json::to_value(&new).unwrap(),
                        "{mode1}/{vibe} hills {hills} flags {flags}"
                    );
                    assert!(!new.custom, "{mode1}/{vibe} hills {hills} stays a built-in");
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 7 * 3 * 8);
}

/// Both `W2_SIDEWALK` and `W2_CROSSING | W2_CROSSING_UNMARKED` can co-occur on
/// one way (`footway=sidewalk` + `crossing=unmarked`), so `cost::lowering` must
/// multiply the sidewalk rise and the quiet-unmarked-crossing sparing rather
/// than taking their max.
#[test]
fn lowering_bounds_cooccurring_sidewalk_and_unmarked_crossing() {
    use crate::graph::{W2_CROSSING, W2_CROSSING_UNMARKED, W2_SIDEWALK};
    use crate::kinds::QUIET;

    let mut net = crate::test_support::Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0]]);
    for i in 0..3 {
        let e = net.edge(i, i + 1);
        e.way.level = QUIET;
        e.way.road_class = RoadClass::Residential as u8;
    }
    net.streets[1].way.road_class = RoadClass::Footway as u8;
    net.streets[1].way.flags2 = W2_SIDEWALK | W2_CROSSING | W2_CROSSING_UNMARKED;
    let g = net.build();

    let s = Params {
        rules: "local-walk".into(),
        foot: true,
        distance_influence: 0.0,
        sidewalk_factor: 1.0,
        quiet_unmarked_crossings: false,
        ..Params::default()
    };
    let t = Params {
        sidewalk_factor: 2.0,
        quiet_unmarked_crossings: true,
        custom: true,
        ..s.clone()
    };
    let l = cost::lowering(&s, &t, false).unwrap();
    // Sidewalk rise (2.0) * spared 0.4 unmarked-crossing cut (2.5) = 5.0.
    assert!((l - 5.0).abs() < 1e-5, "expected combined λ = 5.0, got {l}");
    assert_eq!(cost::lowering(&s, &t, true), Some(l));

    let (ms, mt) = (Metric::lazy(&g, s), Metric::lazy(&g, t));
    for de in 0..g.n_edges() as u32 * 2 {
        let (ws, wt) = (ms.weight(de), mt.weight(de));
        assert!(wt * l >= ws * (1.0 - 1e-5), "de {de}: ws={ws} wt={wt} λ={l}");
    }
    assert!((ms.weight(2) / mt.weight(2) - 5.0).abs() < 1e-4);

    let wd = builtin("walk-direct");
    let wc = Params {
        custom: true,
        ..builtin("walk-chill")
    };
    let l_cross = cost::lowering(&wd, &wc, true).unwrap();
    let (mwd, mwc) = (Metric::lazy(&g, wd), Metric::lazy(&g, wc));
    for de in 0..g.n_edges() as u32 * 2 {
        let (ws, wt) = (mwd.weight(de), mwc.weight(de));
        assert!(wt * l_cross >= ws * (1.0 - 1e-5), "cross de {de}: ws={ws} wt={wt} λ={l_cross}");
    }
}

/// Built-in profile serialized JSON, legacy `SWWGHT04` hashes (for backwards-
/// compatible loading of existing sidecars), current split-turn / car
/// `least_turn` `SWWGHT04` hashes, and `SWTTCH01` turn-table keys stay stable.
#[test]
fn builtin_profile_hashes_and_turn_table_keys_are_unchanged() {
    use crate::hierarchy::{turn_table, weights};
    let g = mixed_streets();
    for (name, legacy_hash, expected_hash) in [
        ("car", "1edf33e6ca2b9308", "1395f4534b3cb8cb"),
        ("car-no-highways", "5c9adab13929c340", "b4db7b598a900884"),
        ("car-fewer-turns", "09588eeb21b936ef", "dc9f38f750c2a251"),
        ("safer", "f38a367669be99ec", "606b763f1f4f471b"),
        ("direct", "570b0c85b14af7e1", "a6f5f72fe8caa2c5"),
        ("explore", "e79079bd74e5c379", "21b71dbde90ba0eb"),
        ("scofflaw", "86468ff63c819b39", "5fb3499da0153abb"),
        ("walk-chill", "3e7fa765b8a7436b", "3e7fa765b8a7436b"),
        ("walk-direct", "cb778f087f9122aa", "cb778f087f9122aa"),
        ("walk-explore", "c3bc0ba93c62f950", "c3bc0ba93c62f950"),
    ] {
        let p = builtin(name);
        let serialized = serde_json::to_value(&p).unwrap();
        assert!(serialized.get("car_toll_priority").is_none(), "{name} must omit default car_toll_priority");
        assert!(serialized.get("car_ferry_priority").is_none(), "{name} must omit default car_ferry_priority");
        if name != "safer" {
            assert!(
                serialized.get("wide_tertiary_factor").is_none(),
                "{name} must omit default wide_tertiary_factor"
            );
        }
        let wp = weights::Profile::of(&g, name, &p);
        let mut legacy = wp.clone();
        legacy.turn_split = false;
        if legacy.params.is_car() {
            legacy.least_turn = false;
            legacy.car_knobs = None;
        }
        assert_eq!(legacy.key_hash(), legacy_hash, "legacy SWWGHT04 hash drifted for {name}");
        assert_eq!(wp.key_hash(), expected_hash, "SWWGHT04 hash drifted for {name}");
    }
    // Plain `fastest` resolves to the exact `car` turn-table key, while
    // `avoidTolls`, `avoidFerries`, `car-blank`, and custom car preferences
    // produce distinct keys so they never falsely match `car.tt`.
    let car = builtin("car");
    let car_tt = turn_table::Profile::of(&g, "car", &car).unwrap();
    let fastest = resolve("car", Some("fastest"), None, Modifiers::default()).unwrap().params;
    let fastest_tt = turn_table::Profile::of(&g, "car", &fastest).unwrap();
    assert_eq!(fastest_tt.key_hash(), car_tt.key_hash());
    assert_eq!(fastest_tt.key(), car_tt.key());

    for (label, p) in [
        (
            "avoidTolls",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
        ),
        (
            "avoidFerries",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_ferries: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
        ),
        ("car-blank", resolve("car", Some("blank"), None, Modifiers::default()).unwrap().params),
        (
            "motorways=0.2",
            resolve("car", Some("fastest"), Some(&json!({"motorways": 0.2})), Modifiers::default())
                .unwrap()
                .params,
        ),
        (
            "tolls=0.2",
            resolve("car", Some("fastest"), Some(&json!({"tolls": 0.2})), Modifiers::default())
                .unwrap()
                .params,
        ),
    ] {
        let tt = turn_table::Profile::of(&g, "", &p).unwrap();
        assert_ne!(tt.key_hash(), car_tt.key_hash(), "{label} must not collide with car.tt");
    }
}

/// Car modifiers (`avoidTolls`, `avoidFerries`) and car preferences compute
/// exact certified `λ` against base `car`, preserve driving `secs`, and yield
/// bit-for-bit identical routes under `PotentialAstar` and plain Dijkstra.
#[test]
fn car_preferences_and_modifiers_match_dijkstra_under_car_hierarchy() {
    use crate::hierarchy::{self, OrderParams, Pool, weights};
    use crate::search::{Search, Snap};
    use std::sync::Arc;

    // 6x6 road grid mixing motorways, trunks, primary, secondary, tertiary,
    // residential, service, tolls, ferries, and co-occurring toll+ferry edges.
    let side = 6u32;
    let mut nodes = Vec::new();
    for y in 0..side {
        for x in 0..side {
            nodes.push([(x as i32) * 5_000, (y as i32) * 5_000]);
        }
    }
    let mut net = crate::test_support::Network::new(&nodes);
    let classes = [
        RoadClass::Motorway,
        RoadClass::Trunk,
        RoadClass::Primary,
        RoadClass::Secondary,
        RoadClass::Tertiary,
        RoadClass::Residential,
        RoadClass::Service,
    ];
    let mut edge_idx = 0usize;
    for y in 0..side {
        for x in 0..side {
            let u = y * side + x;
            for v in [(x + 1 < side).then_some(u + 1), (y + 1 < side).then_some(u + side)].into_iter().flatten() {
                let e = net.edge(u, v);
                e.way.road_class = classes[edge_idx % classes.len()] as u8;
                edge_idx += 1;
            }
        }
    }
    let mut g = net.build();
    let mut car_ways = Vec::with_capacity(g.n_ways());
    for i in 0..g.n_ways() {
        let speed = match i % 5 {
            0 => 130,
            1 => 100,
            2 => 80,
            3 => 50,
            _ => 35,
        };
        let flags = match i % 6 {
            0 => crate::car::CAR_TOLL,
            1 => crate::car::CAR_FERRY,
            2 => crate::car::CAR_TOLL | crate::car::CAR_FERRY,
            _ => 0,
        };
        car_ways.push(crate::car::CarWay {
            fwd: speed,
            bwd: speed,
            flags,
            _pad: 0,
        });
    }
    g.car_ways = car_ways.leak();

    // Build a car-only hierarchy pool (`SWWGHT04` for `car`).
    let dir = std::env::temp_dir().join(format!("sidewinder-car-prefs-hier-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hier_path = dir.join("grid.swmap.hier");
    let j = hierarchy::Junctions::of(&g);
    let ord = hierarchy::junction_order(&j, &OrderParams { leaf: 2, ..Default::default() });
    let h = hierarchy::junction_hierarchy(&j, &ord).unwrap();
    let down = h.down();
    h.write(&hier_path, &json!({ "graph": hierarchy::stamp_of(&g) })).unwrap();
    let car_base = builtin("car");
    let wp = weights::Profile::of(&g, "car", &car_base);
    let wc = weights::customize(&g, &h, &down, &wp);
    weights::write(&weights::path_for(&hier_path, &wp), &g, &h.id(), &wp, &wc, &json!({})).unwrap();
    let pool = Arc::new(Pool::load(&hier_path, &g).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();

    let snap_at = |edge: u32, frac: f64| -> Snap {
        let e = edge as usize;
        let a = g.coord(g.edge_from(e));
        let b = g.coord(g.edge_to(e));
        let point = [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac];
        Snap {
            edge,
            seg: 0,
            frac,
            point,
            dist_m: 0.0,
            original: None,
            dir: None,
        }
    };
    let pairs = [(snap_at(0, 0.2), snap_at((g.n_edges() - 1) as u32, 0.8)), (snap_at(5, 0.5), snap_at(45, 0.5))];

    let matrix: Vec<(&str, Params, f32)> = vec![
        (
            "avoidTolls",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_tolls: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
            1.0,
        ),
        (
            "avoidFerries",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_ferries: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
            1.0,
        ),
        (
            "avoidTolls+avoidFerries",
            resolve(
                "car",
                Some("fastest"),
                None,
                Modifiers {
                    avoid_tolls: true,
                    avoid_ferries: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .params,
            1.0,
        ),
        (
            "motorways=0.2",
            resolve("car", Some("fastest"), Some(&json!({"motorways": 0.2})), Modifiers::default())
                .unwrap()
                .params,
            1.0,
        ),
        (
            "motorways=2",
            resolve("car", Some("fastest"), Some(&json!({"motorways": 2.0})), Modifiers::default())
                .unwrap()
                .params,
            step_value(step_of(2.0).unwrap()) as f32,
        ),
        (
            "motorways=5+tolls=2+ferries=2",
            resolve(
                "car",
                Some("fastest"),
                Some(&json!({"motorways": 5.0, "tolls": 2.0, "ferries": 2.0})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
            (5.0 * step_value(step_of(2.0).unwrap()) * step_value(step_of(2.0).unwrap())) as f32,
        ),
        (
            "no-highways+motorways=2",
            resolve("car", Some("no-highways"), Some(&json!({"motorways": 2.0})), Modifiers::default())
                .unwrap()
                .params,
            1.0,
        ),
        (
            "no-highways+motorways=5",
            resolve("car", Some("no-highways"), Some(&json!({"motorways": 5.0})), Modifiers::default())
                .unwrap()
                .params,
            5.0 / 3.0,
        ),
        ("car-blank", resolve("car", Some("blank"), None, Modifiers::default()).unwrap().params, 1.0),
        (
            "car-blank+turns=0.2+detour=0.2",
            resolve("car", Some("blank"), Some(&json!({"turns": 0.2, "detour": 0.2})), Modifiers::default())
                .unwrap()
                .params,
            1.0,
        ),
        (
            "car-blank+turns=5+detour=5+residential=5",
            resolve(
                "car",
                Some("blank"),
                Some(&json!({"turns": 5.0, "detour": 5.0, "residential": 5.0})),
                Modifiers::default(),
            )
            .unwrap()
            .params,
            5.0,
        ),
        (
            "car-fewer-turns+turns=2",
            resolve("car", Some("fewer-turns"), Some(&json!({"turns": 2.0})), Modifiers::default())
                .unwrap()
                .params,
            1.0,
        ),
    ];

    for (label, p, expected_lambda) in matrix {
        let l = cost::lowering(&car_base, &p, false).unwrap_or_else(|| panic!("{label}: expected finite λ"));
        assert!((l - expected_lambda).abs() < 1e-3, "{label}: got λ={l}, expected {expected_lambda}");
        let pot = pool.potential_for(&g, &p).unwrap_or_else(|| panic!("{label}: expected car potential"));
        assert!(
            (pot.divide - expected_lambda).abs() < 1e-3,
            "{label}: divide={} expected {expected_lambda}",
            pot.divide
        );
        let m_plain = Metric::lazy(&g, p.clone());
        let m_pot = Metric::lazy(&g, p.clone()).with_potential(Some(pot));
        let mut s_plain = Search::new(&g);
        let mut s_pot = Search::new(&g);
        for (a, b) in &pairs {
            let r_plain = s_plain.route(&g, &m_plain, a, b).unwrap();
            let r_pot = s_pot.route(&g, &m_pot, a, b).unwrap();
            assert!(
                (r_plain.weight - r_pot.weight).abs() <= 1e-3 * r_plain.weight.max(1.0),
                "{label}: PotentialAstar weight {} != Dijkstra weight {}",
                r_pot.weight,
                r_plain.weight
            );
        }
    }
}

#[test]
fn character_preferences_and_custom_character_ids() {
    use crate::graph::{CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT};

    // All 5 new character dials apply onto `char_factors[1..6]`, and `vibrant` multiplies `char_factors[0]`.
    let r = resolve(
        "bike",
        Some("explore"),
        Some(&json!({
            "vibrant": 2.0,
            "indie": 3.0,
            "nightlife": 4.0,
            "food": 0.5,
            "culture": 2.0,
            "waterfront": 0.25
        })),
        Modifiers::default(),
    )
    .unwrap();
    assert!((r.params.char_factors[CH_VIBRANT] - 1.5 * 2.0).abs() < 0.15);
    assert!((r.params.char_factors[CH_INDIE] - 3.0).abs() < 0.2);
    assert!((r.params.char_factors[CH_NIGHTLIFE] - 4.0).abs() < 0.25);
    assert!((r.params.char_factors[CH_FOOD] - 0.5).abs() < 0.05);
    assert!((r.params.char_factors[CH_CULTURE] - 1.25 * 2.0).abs() < 0.15);
    assert!((r.params.char_factors[CH_WATERFRONT] - 1.6 * 0.25).abs() < 0.05);

    // Non-neutral custom `.char` channels update `id_with_character`, echo in `character`, and reject car/scofflaw.
    let mut base = resolve("bike", Some("direct"), None, Modifiers::default()).unwrap();
    let id_before = base.echo()["id"].as_str().unwrap().to_string();
    base.apply_custom_character(vec![("street_art".into(), step_of(3.0).unwrap())]).unwrap();
    assert!(base.params.custom);
    assert!(base.has_non_neutral_character());
    let echo = base.echo();
    assert_ne!(echo["id"].as_str().unwrap(), id_before);
    assert!(echo["character"]["street_art"].as_f64().unwrap() > 2.8);

    let mut car = resolve("car", Some("fastest"), None, Modifiers::default()).unwrap();
    assert!(car.apply_custom_character(vec![("street_art".into(), 4)]).is_err());
    let mut scofflaw = resolve("bike", Some("scofflaw"), None, Modifiers::default()).unwrap();
    assert!(scofflaw.apply_custom_character(vec![("street_art".into(), 4)]).is_err());
}
