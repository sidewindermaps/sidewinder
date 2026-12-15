use super::*;
use crate::cost;
use crate::cost::Metric;
use serde_json::json;

fn builtin(name: &str) -> Params {
    Params::builtin(name, None).unwrap()
}

fn on(start: &str, prefs: Value) -> Params {
    let base = builtin(start);
    Preferences::from_value(base.foot, &prefs).unwrap().apply(&base, start).unwrap()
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
    ] {
        let base = builtin(name);
        let same = Preferences::none(base.foot).apply(&base, name).unwrap();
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
            let r = resolve(mode, Some(v2), None, Modifiers { new_rider, cargo, step_free }).unwrap();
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
        assert!(!r.params.custom, "a built-in with a hill setting, as v1's (one-api.md 2.4)");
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
    let bad = |walk: bool, v: Value| Preferences::from_value(walk, &v).unwrap_err();
    assert_eq!(bad(false, json!({"park": 1.5})), "There's no preference called park.");
    assert_eq!(bad(false, json!({"sidewalks": 2})), "sidewalks is a walking preference.");
    assert_eq!(bad(true, json!({"turns": 2})), "turns is a bike preference.");
    assert_eq!(bad(true, json!({"fastRoads": 2})), "fastRoads is a bike preference.");
    assert_eq!(bad(false, json!({"parks": 6})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(false, json!({"parks": 0.1})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(false, json!({"parks": null})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(false, json!({"parks": "2"})), "parks is a number from 0.2 to 5.");
    assert_eq!(bad(false, json!([1])), "preferences is an object of numbers, like {\"parks\": 2}.");
    // The ends are the range's, and rounding to a step isn't an error.
    let p = Preferences::from_value(false, &json!({"parks": 0.2, "busy": 5, "vibrant": 1.52})).unwrap();
    assert_eq!((p.step("parks"), p.step("busy"), p.step("vibrant")), (-16, 16, 4));
    assert!((p.get("vibrant") - 1.4953).abs() < 1e-3);
    assert_eq!(p.echo()["vibrant"], json!(1.495));
    assert_eq!(p.echo()["parks"], json!(0.2));
    assert_eq!(p.echo()["busy"], json!(5.0));
    // Only canonical preference names are echoed (no deprecated `lively` duplicate).
    assert!(p.echo().get("lively").is_none());
    assert_eq!(p.echo().as_object().unwrap().len(), 18);
    assert_eq!(Preferences::none(true).echo().as_object().unwrap().len(), 16);
    // The echo, sent back, is the same profile.
    assert_eq!(Preferences::from_value(false, &p.echo()).unwrap(), p);
    // An id over the mode, the start and the rounded values.
    assert_eq!(
        p.id("safer"),
        Preferences::from_value(false, &json!({"parks": 0.2, "busy": 5, "vibrant": 1.5}))
            .unwrap()
            .id("safer")
    );
    assert_ne!(p.id("safer"), p.id("blank"));
    assert_ne!(Preferences::none(false).id("direct"), Preferences::none(true).id("direct"));
    assert!(p.id("safer").starts_with("p2-") && p.id("safer").len() == 19);
}

/// `lively`, vibrant's name before 1.2.0, still sets it; both sent must
/// agree; and a profile keeps the id it had under the old name (#150).
#[test]
fn vibrant_by_its_old_name() {
    let by = |walk: bool, v: Value| Preferences::from_value(walk, &v);
    let new = by(true, json!({"vibrant": 5, "parks": 0.5})).unwrap();
    assert_eq!(by(true, json!({"lively": 5, "parks": 0.5})).unwrap(), new);
    assert_eq!(by(true, json!({"lively": 5, "vibrant": 5.0, "parks": 0.5})).unwrap(), new);
    assert_eq!(by(true, json!({"lively": 4.9, "vibrant": 5, "parks": 0.5})).unwrap(), new, "the same step");
    assert_eq!(
        by(false, json!({"vibrant": 2, "lively": 3})).unwrap_err(),
        "lively is the old name of vibrant, and they differ (3 and 2): send vibrant alone."
    );
    assert_eq!(by(false, json!({"lively": 9})).unwrap_err(), "lively is a number from 0.2 to 5.");
    // Ids from 1.1.2, when the preference was called lively.
    assert_eq!(new.id("walk-explore"), "p2-1f3a873ae546da18");
    assert_eq!(by(false, json!({"vibrant": 3})).unwrap().id("safer"), "p2-d27c491054d0e5bb");
    assert!(crate::preferences::is_name("lively") && crate::preferences::is_name("vibrant"));
}

#[test]
fn starts_and_refusals() {
    let err = |mode: &str, profile: &str, prefs: Value| resolve(mode, Some(profile), Some(&prefs), Modifiers::default()).unwrap_err();
    assert_eq!(err("bike", "chill", json!({})), "There's no profile called chill for bikes.");
    assert_eq!(err("walk", "safer", json!({})), "There's no profile called safer for walks.");
    assert_eq!(err("car", "blank", json!({})), "There's no profile called blank for drives.");
    assert_eq!(err("boat", "safer", json!({})), "There's no boat mode.");
    assert_eq!(err("bike", "scofflaw", json!({"parks": 2})), "Scofflaw takes only hills and alleys.");
    assert_eq!(err("car", "fastest", json!({"parks": 2})), "Drives take no preferences yet.");
    assert_eq!(
        err("bike", "direct", json!({"crossings": 2})),
        "Direct doesn't price crossings, so there's nothing to turn up or down. Start from blank to set crossings."
    );
    // Explore has priced turns since 1.5.0 (#217), so it takes them: half as
    // many turns is its 6 s doubled.
    let explore = resolve("bike", Some("explore"), Some(&json!({"turns": 0.5})), Modifiers::default()).unwrap();
    assert!((explore.params.right - 12.0).abs() < 0.2 && explore.params.right == explore.params.left);
    // At 1 they're the start's own, and fine.
    assert!(resolve("bike", Some("direct"), Some(&json!({"crossings": 1})), Modifiers::default()).is_ok());
    // Scofflaw as it is is fine.
    assert!(resolve("bike", Some("scofflaw"), Some(&json!({})), Modifiers::default()).is_ok());
}

/// profiles.md section 4: each built-in as dials on blank gets the prices
/// it was read from (with every preference "up is more of it").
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
    net.build()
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
    ] {
        let walk = builtin(model).foot;
        for name in Preferences::none(walk).names() {
            for end in [LOW, HIGH] {
                cases.push((start, model, json!({ *name: end })));
            }
        }
        // Every preference the start prices, at an end together.
        let priced: Vec<&str> = Preferences::none(walk)
            .names()
            .iter()
            .copied()
            .filter(|n| {
                Preferences::from_value(walk, &json!({ *n: HIGH }))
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
    // And against another model's weights: blank on foot under Direct's walk.
    let mut checked = 0;
    for (start, model, prefs) in cases {
        let base = builtin(model);
        let Ok(t) = Preferences::from_value(base.foot, &prefs).unwrap().apply(&base, start) else {
            continue; // a preference the start doesn't price
        };
        let mut bounds = vec![base.clone()];
        if model == "walk-blank" {
            bounds.push(builtin("walk-direct"));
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
            // (Hills, sights and the places' vibrant count need a map's slopes and places.)
            let plain = [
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
            ];
            if prefs.as_object().unwrap().len() == 1 && s.rules == base.rules && plain.iter().any(|n| prefs.get(*n).is_some()) {
                assert!(l == 1.0 || worst > 1.0 + (l - 1.0) * 0.5, "{start} {prefs}: λ {l}, worst ratio {worst}");
            }
            checked += 1;
        }
    }
    assert!(checked > 250, "{checked}");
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
    // Only a custom profile is bounded by another table: a built-in's model
    // keeps the estimates it had before v2.
    assert_eq!(cost::lowering(&builtin("walk-direct"), &builtin("walk-chill"), false), None);
    assert_eq!(cost::lowering(&builtin("walk-direct"), &builtin("walk-blank"), false), None);
    // Blank by bike reads protected lanes, which Direct and Explore don't, and
    // Safer grades busy riding, which blank doesn't: none of them bounds it.
    for s in ["direct", "explore", "safer"] {
        assert_eq!(cost::lowering(&builtin(s), &builtin("bike-blank"), false), None, "{s}");
    }
}

/// The reviewer's cross-pair check (#84 review), seeded: every built-in
/// model against a few thousand random
/// custom profiles with preferences at the dial ends, on every stretch and
/// turn of the fixture: where `cost::lowering` gives a λ, no estimate made
/// from the built-in's costs (divided by λ, or in `cost::bound`'s form)
/// exceeds the custom profile's true cost.
#[test]
fn every_builtin_bounds_random_custom_profiles_where_it_says_so() {
    let g = mixed_streets();
    let bike_s = ["safer", "direct", "explore", "bike-blank"];
    let walk_s = ["walk-chill", "walk-direct", "walk-explore", "walk-blank"];
    let models: Vec<(bool, &str, Params)> = bike_s
        .iter()
        .map(|n| (false, *n, cost::profile_only(&builtin(n))))
        .chain(walk_s.iter().map(|n| (true, *n, cost::profile_only(&builtin(n)))))
        .collect();
    let mut seed = 0x1234_5678_u32;
    let mut next = |k: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed % k
    };
    let (mut pairs, mut bounded, mut fails) = (0, 0, Vec::new());
    for trial in 0..2500 {
        let walk = next(2) == 1;
        let starts: &[&str] = if walk {
            &["walk-blank", "walk-chill", "walk-direct", "walk-explore"]
        } else {
            &["bike-blank", "safer", "direct", "explore"]
        };
        let start = starts[next(starts.len() as u32) as usize];
        let mut prefs = Preferences::none(walk);
        for n in prefs.names() {
            if next(3) == 0 {
                prefs = prefs.with_step(n, [-16, -8, 8, 16][next(4) as usize]);
            }
        }
        let Ok(mut t) = prefs.apply(&builtin(start), start) else { continue };
        t.custom = true;
        let mt = Metric::lazy(&g, t.clone());
        for (_, name, s) in models.iter().filter(|m| m.0 == walk) {
            pairs += 1;
            let ms = Metric::lazy(&g, s.clone());
            for turns in [false, true] {
                let Some(l) = cost::lowering(s, &t, turns) else { continue };
                let (divide, per_m) = cost::bound(s, &t, turns).unwrap();
                bounded += 1;
                for de in 0..g.n_edges() as u32 * 2 {
                    let (ws, wt) = (ms.weight(de), mt.weight(de));
                    let len = g.edge_len((de >> 1) as usize);
                    if ws.is_finite() && (wt * l < ws * (1.0 - 1e-5) || wt * (1.0 + 1e-5) < ws / divide + per_m * len) {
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

/// The one API (#138, one-api.md 2.3): every request v1 could make, said in
/// the new names, resolves to v1's model exactly: every field, and still a
/// built-in. `preferAlleys` is the one exception (2.4) and isn't here.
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
