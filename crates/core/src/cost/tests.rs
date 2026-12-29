use super::metric::{Decided, RoughNames, busy_turns};
use super::nearby::{MAX_CUSTOM_NEARBY, bit, signals_within, stops_within};
use super::params::min_weight_per_m;
use super::*;
use crate::graph;
use crate::kinds;
use std::sync::Arc;

#[test]
fn stored_bearings_turn_as_their_degrees_do() {
    use rayon::prelude::*;
    // Every pair of stored bearings, 0 to 360.00 degrees.
    let differ = (0..=36000u16)
        .into_par_iter()
        .map(|a| {
            (0..=36000u16)
                .filter(|&b| super::bearing_delta(a, b).to_bits() != super::angle_delta(f64::from(a) / 100.0, f64::from(b) / 100.0).to_bits())
                .count()
        })
        .sum::<usize>();
    assert_eq!(differ, 0);
}

#[test]
fn filtered_turns_keep_crossing_arms_and_scalar_prices() {
    use crate::test_support::Network;
    for extra in [0, 15] {
        let mut nodes = vec![[-1000, 0], [0, 0], [1000, 0], [0, -1000], [0, 1000]];
        nodes.extend((0..extra).map(|i| [1000, 100 + i * 100]));
        for flags in [0, kinds::N_TURN_BAN, kinds::N_BLOCKS_BIKE | kinds::N_BLOCKS_FOOT] {
            let mut n = Network::new(&nodes);
            n.edge(0, 1);
            n.edge(1, 2);
            for v in 3..nodes.len() {
                n.edge(1, v as u32).way.level = kinds::BUSY;
            }
            n.flags[1] = flags;
            let mut g = n.build();
            g.turn_bans = &[[0, 4]];
            for model in ["safer", "direct", "walk-chill", "bike-blank"] {
                let p = Params::builtin(model, None).unwrap();
                for m in [Metric::lazy(&g, p.clone()), Metric::cached(&g, p)] {
                    if model == "safer" && flags == 0 {
                        assert!(m.turn(0, 2) > 0.0, "excluded busy arms still price crossing them");
                    }
                    for keep in [None, Some(2), Some(4), Some(1)] {
                        let mut costs = vec![123.0];
                        let mut asked = Vec::new();
                        m.turns_from_allowed(0, &mut costs, |i, a| {
                            asked.push((i, a));
                            Some(a) == keep
                        });
                        assert!(asked.iter().all(|&(i, a)| g.out_arcs(1)[i] == a));
                        assert!(asked.windows(2).all(|w| w[0].0 < w[1].0), "each departure asked once, in order");
                        assert_eq!(costs.len(), g.out_arcs(1).len());
                        for (&a, &price) in g.out_arcs(1).iter().zip(&costs) {
                            let expected = if Some(a) == keep { m.turn(0, a) } else { INF };
                            assert_eq!(price.to_bits(), expected.to_bits(), "{model}: 0 -> {a}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn junction_turns_match_each_turn_to_the_bit() {
    use crate::test_support::Network;
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let mut models: Vec<Params> = [
        "safer",
        "direct",
        "scofflaw",
        "explore",
        "walk-chill",
        "walk-direct",
        "walk-explore",
        "bike-blank",
        "walk-blank",
    ]
    .iter()
    .map(|m| Params::builtin(m, None).unwrap())
    .collect();
    for (m, ov) in [
        ("direct", r#"{"right":-1.0,"sharp_extra":-3.0}"#),
        ("walk-direct", r#"{"cross_busy":0.0,"cross_moderate":0.0}"#),
        ("safer", r#"{"through_busy":0.0,"through_busy_light":0.0,"bike_crossings":false}"#),
        ("bike-blank", r#"{"cross_stop_all_factor":0.5,"cross_stop_approach_factor":2.0}"#),
    ] {
        models.push(Params::builtin(m, Some(ov)).unwrap());
    }
    // A price of -0.0, or a stop's factor that can't keep +0.0, is busy.
    for p in [
        Params {
            cross_moderate: -0.0,
            ..Params::builtin("direct", None).unwrap()
        },
        Params {
            cross_stop_all_factor: f32::INFINITY,
            crossing_signal_radius: 25.0,
            ..Params::builtin("direct", None).unwrap()
        },
    ] {
        assert!(busy_turns(&p));
        models.push(p);
    }
    let busy: Vec<bool> = models.iter().map(busy_turns).collect();
    assert_eq!(
        busy,
        [true, false, false, true, true, true, true, true, true, false, false, true, true, true, true]
    );
    for _ in 0..300 {
        // A junction of 2 to 7 arms at random headings, levels and controls.
        let arms = 1 + rnd(6) as usize;
        let mut nodes = vec![[0, 0], [-1000, rnd(400) as i32 - 200]];
        nodes.extend((0..arms).map(|_| [rnd(2000) as i32 - 1000, rnd(2000) as i32 - 1000]));
        let mut n = Network::new(&nodes);
        for v in 1..nodes.len() as u32 {
            let s = if rnd(2) == 0 { n.edge(v, 0) } else { n.edge(0, v) };
            s.way.level = rnd(3) as u8;
            if rnd(5) == 0 {
                s.way.flags |= graph::W_ROUNDABOUT;
            }
            if rnd(6) == 0 {
                s.way.flags2 |= graph::W2_CROSSING_SIGNALS;
            }
            if rnd(6) == 0 {
                s.way.flags3 |= graph::W3_LEFT_HAND;
            }
            if rnd(4) == 0 {
                s.way.infra = kinds::INFRA_PROTECTED;
            }
        }
        n.flags[0] = [0, kinds::N_SIGNALS, kinds::N_STOP, kinds::N_CROSSING][rnd(4) as usize];
        let mut g = n.build();
        if rnd(3) == 0 {
            // Two arms split from one street (`street_context_id`).
            g.street_context = Box::leak(vec![[0, 0, 0], [1, 0, 0]].into_boxed_slice());
        }
        for p in &models {
            let m = Metric::lazy(&g, p.clone());
            for &de_in in g.out_arcs(0) {
                let de_in = de_in ^ 1;
                let mut costs = Vec::new();
                m.turns_from(de_in, &mut costs);
                for (&a, &price) in g.out_arcs(0).iter().zip(&costs) {
                    assert_eq!(price.to_bits(), m.turn(de_in, a).to_bits(), "{}: {de_in} -> {a}", p.rules);
                }
            }
        }
    }
}

#[test]
fn decided_tables_match_their_formulas_to_the_bit() {
    let n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
    let g = n.build();
    for grade in [0.9f32, 0.5, 0.0, 1.0, 1.5, -0.25, f32::NAN] {
        let p = Params {
            busy_grade: grade,
            ..Params::default()
        };
        let d = Decided::new(&g, &p);
        for severity in (0..=20).map(|i| i as f32 * 0.25).chain([-0.0, 0.1, 100.0, f32::NAN]) {
            assert_eq!(
                d.busy_grade(&p, severity).to_bits(),
                grade.clamp(0.0, 1.0).powf(severity).to_bits(),
                "{grade} {severity}"
            );
        }
    }
    for (hills, k) in [("avoid", 2.0f32), ("seek", 1.0), ("seek", 0.5)] {
        let p = Params {
            hills: hills.into(),
            hills_strength: k,
            ..Params::default()
        };
        let d = Decided::new(&g, &p);
        let bases: &[f32] = if hills == "avoid" {
            &[0.4, 0.7, 1.3, 1.2]
        } else {
            &[2.5, 2.0, 1.5, 0.5, 1.8, 1.4, 0.7, 1.3]
        };
        for (f, b) in d.hill.iter().zip(bases) {
            assert_eq!(f.to_bits(), b.powf(k).to_bits());
        }
    }
    let p = Params {
        hills: "flat".into(),
        ..Params::default()
    };
    assert!(Decided::new(&g, &p).modifiers && !Decided::new(&g, &Params::default()).modifiers);
}

#[test]
fn rough_names_answer_as_the_names_do() {
    let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
    n.edge(0, 1);
    let mut g = n.build();
    let names = ["", "gravel", "asphalt", "sand", "fine_gravel", "cobblestone", "paved"];
    let mut offsets = vec![0u32];
    let mut bytes = Vec::new();
    for name in names {
        bytes.extend_from_slice(name.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    bytes.extend_from_slice(&[b'g', 0xff]);
    offsets.push(bytes.len() as u32);
    g.str_offsets = Box::leak(offsets.into_boxed_slice());
    g.str_bytes = Box::leak(bytes.into_boxed_slice());
    let rough = RoughNames::default();
    for _ in 0..2 {
        for id in 0..=names.len() as u32 {
            assert_eq!(rough.get(&g, id), kinds::is_rough(g.name(id)));
            assert_eq!(g.name_is_empty(id), g.name(id).is_empty());
        }
    }
}

#[test]
fn experimental_negative_turn_prices_disable_dominance() {
    let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
    n.edge(0, 1);
    let g = n.build();
    for model in ["safer", "direct", "walk-chill", "bike-blank"] {
        assert!(Metric::lazy(&g, Params::builtin(model, None).unwrap()).nonnegative_turns());
    }
    for field in [
        "right",
        "left",
        "sharp_extra",
        "u_turn",
        "left_across_busy",
        "left_across_busy_light",
        "enter_busy",
        "cross_busy",
        "cross_busy_light",
        "cross_moderate",
        "through_busy",
        "through_busy_light",
        "cross_stop_all_factor",
        "cross_stop_approach_factor",
    ] {
        let change = serde_json::json!({field: -1.0}).to_string();
        let p = Params::builtin("safer", Some(&change)).unwrap();
        assert!(!Metric::lazy(&g, p).nonnegative_turns(), "{field}");
    }
    let mut p = Params::builtin("safer", None).unwrap();
    p.cross_busy = f32::NAN;
    assert!(!Metric::lazy(&g, p).nonnegative_turns());
    for bad in [
        Params {
            car_turn_extra: -1.0,
            ..Params::builtin("car", None).unwrap()
        },
        Params {
            car_bend_extra: -1.0,
            ..Params::builtin("car", None).unwrap()
        },
        Params {
            car_turn_extra: f32::INFINITY,
            ..Params::builtin("car", None).unwrap()
        },
        Params {
            car_bend_extra: f32::NAN,
            ..Params::builtin("car", None).unwrap()
        },
    ] {
        assert!(!Metric::lazy(&g, bad).nonnegative_turns());
    }
}

#[test]
fn overlay_views_share_weights_and_restriction_copies_before_writing() {
    let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
    n.edge(0, 1);
    let g = n.build();
    let base = Metric::cached(&g, crate::test_support::plain());
    let mut view = base.with_overlay(Arc::new(Overlay::new(vec![(0, 120.0)])));
    assert!(Arc::ptr_eq(base.cache.as_ref().unwrap(), view.cache.as_ref().unwrap()));
    let retry = Metric::lazy(&g, base.p.clone()).with_overlay_from(&view);
    assert!(Arc::ptr_eq(view.overlay.as_ref().unwrap(), retry.overlay.as_ref().unwrap()));
    view.restrict(|_| false);
    assert!(!view.usable(0));
    assert!(base.usable(0));
    assert_eq!(retry.weight(0), base.weight(0) + 120.0);
}

#[test]
fn turns_are_signed_right_positive() {
    assert_eq!(angle_delta(350.0, 10.0), 20.0);
    assert_eq!(angle_delta(10.0, 350.0), -20.0);
    assert_eq!(angle_delta(0.0, 90.0), 90.0);
    assert_eq!(angle_delta(90.0, 0.0), -90.0);
    assert_eq!(angle_delta(0.0, 180.0), 180.0);
}

/// Legacy model aliases keep mapping to their canonical names so existing
/// scripts and configs continue to resolve identically.
#[test]
fn the_old_model_names_are_aliases() {
    for (old, new) in [
        ("calm", "safer"),
        ("alleycat", "scofflaw"),
        ("walk-local", "walk-chill"),
        ("car-no-motorways", "car-no-highways"),
    ] {
        assert_eq!(canonical_model(old), new);
        assert_eq!(canonical_model(new), new);
        let (a, b) = (Params::builtin(old, None).unwrap(), Params::builtin(new, None).unwrap());
        assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::to_value(&b).unwrap(), "{old}");
        let changed = r#"{"right": 3}"#;
        assert_eq!(Params::builtin(old, Some(changed)).unwrap().right, 3.0, "{old} with changes");
    }
    assert_eq!(canonical_model("direct"), "direct");
    assert!(Params::builtin("gh-calm", None).is_err());
    assert!(Params::builtin("calm-ish", None).is_err());
}

#[test]
fn builtins_and_changes() {
    let calm = Params::builtin("safer", None).unwrap();
    assert!(calm.turns && calm.busy_factor < 1.0 && calm.footway_factor < 1.0);
    let plain = crate::test_support::plain();
    assert!(!plain.turns && plain.u_turn.is_infinite());
    let tuned = Params::builtin("safer", Some(r#"{"right": 3, "busy_factor": 0.5}"#)).unwrap();
    assert_eq!((tuned.right, tuned.busy_factor), (3.0, 0.5));
    assert!(Params::builtin("safer", Some(r#"{"no_such_knob": 1}"#)).is_err());
    let blank = Params::builtin("bike-blank", Some(r#"{"new_rider": true}"#)).unwrap();
    assert!(blank.new_rider && blank.u_turn.is_infinite(), "a model that never U-turns survives a change");
    assert!(Params::builtin("no-such-model", None).is_err());
}

#[test]
fn requests_map_to_models() {
    let avoid = Params::for_request("bike", "calm", false, false, "avoid", false, false).unwrap();
    assert_eq!((avoid.rules.as_str(), avoid.hills.as_str(), avoid.hills_strength), ("safer", "avoid", 2.0));
    let seek = Params::for_request("bike", "wander", false, false, "seek", false, false).unwrap();
    assert_eq!((seek.rules.as_str(), seek.hills_strength), ("gh-fun", 1.0));
    let direct = Params::for_request("bike", "direct", true, true, "any", true, false).unwrap();
    assert!(
        !direct.new_rider && direct.cargo && !direct.step_free,
        "a new rider's setting only shapes Calm; step-free is for walks"
    );
    let walk = Params::for_request("foot", "calm", true, true, "avoid", true, false).unwrap();
    assert!(walk.foot && walk.rules == "local-walk" && walk.step_free && !walk.cargo && !walk.new_rider);
    assert_eq!(walk.hills_strength, 1.0, "walks avoid hills at strength 1");
    assert!(Params::for_request("car", "calm", false, false, "any", false, false).is_err());
    assert!(Params::for_request("bike", "scenic", false, false, "any", false, false).is_err());
}

#[test]
fn explore_walks_mind_busy_streets_less_than_local() {
    for (profile, model, beside, vibrant) in [
        ("wander", "walk-explore", 0.5, 0.8),
        ("explore", "walk-explore", 0.5, 0.8),
        ("calm", "walk-chill", 0.2, 0.8),
        ("direct", "walk-direct", 1.0, 1.0),
    ] {
        let request = Params::for_request("foot", profile, false, false, "any", false, false).unwrap();
        let builtin = Params::builtin(model, None).unwrap();
        for p in [request, builtin] {
            assert!(p.foot);
            assert_eq!((p.beside_busy_factor, p.vibrant_busy_factor), (beside, vibrant), "{profile}");
        }
    }
    for profile in ["calm", "direct", "wander", "explore", "alleycat"] {
        let p = Params::for_request("bike", profile, false, false, "any", false, false).unwrap();
        assert!(!p.foot);
        assert_eq!((p.beside_busy_factor, p.vibrant_busy_factor), (1.0, 1.0), "{profile}");
    }
}

#[test]
fn alleys_are_preferred_by_bike_in_calm_explore_and_alleycat() {
    let alleys = |mode, profile| Params::for_request(mode, profile, false, false, "any", false, true).unwrap();
    let (calm, explore) = (alleys("bike", "calm"), alleys("bike", "explore"));
    assert!(calm.prefer_alleys && calm.alley_factor == 3.3);
    assert!(explore.prefer_alleys && explore.alley_factor == 2.2);
    assert!(!alleys("bike", "direct").prefer_alleys, "Direct is unchanged");
    assert!(!alleys("foot", "calm").prefer_alleys, "walks ignore it");
    let alleycat = alleys("bike", "alleycat");
    assert!(!alleycat.prefer_alleys && alleycat.alleycat_alley == 3.0);
    assert_eq!(
        Params::for_request("bike", "alleycat", false, false, "any", false, false)
            .unwrap()
            .alleycat_alley,
        1.5
    );
    assert_eq!(modifier_factor_max(&calm), 3.3, "the bound is divided by the alley factor");
    let plain = Params::for_request("bike", "calm", false, false, "any", false, false).unwrap();
    assert_eq!(serde_json::to_value(profile_only(&calm)).unwrap(), serde_json::to_value(plain).unwrap());
}

#[test]
fn sights_are_graded_by_score_in_explore_and_wander_only() {
    use crate::graph::{AREA_PARK, AREA_SIGHT_SHIFT, AREA_VIBRANT, grade_of_score};
    assert_eq!(
        [3.9, 4.0, 4.9, 5.0, 6.5, 9.9, 10.0, 12.0, f32::NAN].map(grade_of_score),
        [0, 1, 1, 2, 3, 6, 7, 7, 0]
    );
    let area = |score: f32| grade_of_score(score) << AREA_SIGHT_SHIFT;
    let explore = Params::for_request("bike", "wander", false, false, "any", false, false).unwrap();
    assert_eq!(sight_priority(area(10.0), explore.sight_factor), 3.0);
    assert!((sight_priority(area(4.0), explore.sight_factor) - (1.0 + 2.0 / 7.0)).abs() < 1e-6);
    assert_eq!(sight_priority(0, explore.sight_factor), 1.0);
    // Graded: a better sight is always worth more, and none less than none.
    let grades: Vec<f32> = (0..=7).map(|g| sight_priority(g << AREA_SIGHT_SHIFT, explore.sight_factor)).collect();
    assert!(grades.windows(2).all(|w| w[1] > w[0]), "{grades:?}");
    // The other flags don't read as a sight, nor a sight as them.
    assert_eq!(sight_priority(AREA_PARK | AREA_VIBRANT, explore.sight_factor), 1.0);
    let wander = Params::for_request("foot", "wander", false, false, "any", false, false).unwrap();
    assert_eq!(wander.sight_factor, 4.0);
    for (mode, profile) in [("bike", "calm"), ("bike", "direct"), ("bike", "alleycat"), ("foot", "calm"), ("foot", "direct")] {
        let p = Params::for_request(mode, profile, false, false, "any", false, false).unwrap();
        assert_eq!(p.sight_factor, 1.0, "{mode} {profile}");
        assert_eq!(sight_priority(area(10.0), p.sight_factor), 1.0);
    }
    // The search's bound allows for the cheapest stretch, past a sight.
    assert!(
        min_weight_per_m(&explore)
            < min_weight_per_m(&Params {
                sight_factor: 1.0,
                ..explore.clone()
            })
    );
}

#[test]
fn stops_within_handles_huge_and_nonpositive_radii_and_lru_evicts_oldest() {
    let mut n = crate::test_support::Network::new(&[[0, 0], [1000, 0]]);
    n.flags[1] = kinds::N_STOP | kinds::N_STOP_ALL | kinds::N_SIGNALS;
    n.edge(0, 1).way.level = kinds::BUSY;
    let g = n.build();

    assert!(stops_within(&g, 0.0, true).is_empty());
    assert!(stops_within(&g, -1.0, false).is_empty());
    assert!(stops_within(&g, f32::NAN, true).is_empty());
    assert!(stops_within(&g, f32::INFINITY, true).is_empty());
    assert!(!stops_within(&g, 1e12, true).is_empty());
    assert!(!stops_within(&g, 1e12, false).is_empty());

    for r in 1..=8 {
        let _ = nearby_signals(&g, r as f32);
    }
    // Touch radius 1.0 so radius 2.0 becomes least recently used, then insert 9.0.
    let _ = nearby_signals(&g, 1.0);
    let _ = nearby_signals(&g, 9.0);
    let keys: Vec<u32> = g.custom_nearby_signals.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(keys.len(), MAX_CUSTOM_NEARBY);
    assert!(keys.contains(&1.0f32.to_bits()));
    assert!(!keys.contains(&2.0f32.to_bits()));
}

#[test]
fn params_reject_negative_weights_caps_and_compute_on_guards_bad_outputs() {
    for bad in [
        r#"{"distance_influence": -1.0}"#,
        r#"{"detour_cap": -0.5}"#,
        r#"{"detour_extra_m": -1.0}"#,
        r#"{"long_leg_m": -10.0}"#,
        r#"{"long_leg_weight": 0.99}"#,
        r#"{"tile_leg_weight": 0.5}"#,
        r#"{"park_factor": -1.0}"#,
        r#"{"hills_strength": -0.1}"#,
        r#"{"class_dials": [-0.5, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]}"#,
    ] {
        assert!(Params::builtin("safer", Some(bad)).is_err(), "expected Err for {bad}");
    }

    // Valid zero-length stretch remains zero weight/seconds, while negative or zero-speed
    // corrupt inputs are clamped to (INF, INF) by compute_on.
    let mut n = crate::test_support::Network::new(&[[0, 0], [0, 0]]);
    n.edge(0, 1);
    let mut g = n.build();
    let m_zero = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    assert_eq!(m_zero.weight_and_seconds(0), (0.0, 0.0));

    let set_len = |g: &mut crate::graph::Graph, len: &'static [f32]| {
        if let graph::GraphLayout::V4 { edge_len, .. } = &mut g.layout {
            *edge_len = len;
        }
    };
    set_len(&mut g, &[-10.0]);
    let m_neg = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    assert_eq!(m_neg.weight_and_seconds(0), (INF, INF));

    set_len(&mut g, &[100.0]);
    let mut bad_way = g.way_of(0);
    bad_way.bike_speed_fwd = -5.0;
    g.set_v4_ways(Box::leak(vec![bad_way].into_boxed_slice()));
    let m_neg_speed = Metric::lazy(&g, Params::builtin("safer", None).unwrap());
    assert_eq!(m_neg_speed.weight_and_seconds(0), (INF, INF));
}

#[test]
fn max_finite_turn_bounds_every_finite_turn() {
    // 4-way crossroads mixing busy, moderate, and quiet roads, both lit and unlit.
    let mut n = crate::test_support::Network::new(&[[0, 0], [0, 1000], [1000, 0], [0, -1000], [-1000, 0]]);
    n.edge(0, 1).way.level = kinds::BUSY;
    n.edge(0, 3).way.level = kinds::BUSY;
    n.edge(0, 2).way.level = kinds::QUIET;
    n.edge(0, 4).way.level = kinds::MODERATE;
    let base = n.build();
    for flags in [0u32, u32::from(kinds::N_SIGNALS), u32::from(kinds::N_CROSSING)] {
        let mut g = base.clone();
        g.node_flags = Box::leak(vec![flags; g.n_nodes()].into_boxed_slice());
        for name in ["direct", "safer", "explore", "walk-direct", "walk-chill", "walk-explore"] {
            let m = Metric::lazy(&g, Params::builtin(name, None).unwrap());
            let bound = m.max_finite_turn();
            for de_in in 0..(g.n_edges() * 2) as u32 {
                let v = g.head(de_in);
                for &de_out in g.out_arcs(v) {
                    let t = m.turn(de_in, de_out);
                    if t.is_finite() {
                        assert!(t <= bound + 1e-4, "{name} turn {de_in}->{de_out} = {t} > max_finite_turn {bound}");
                    }
                }
            }
        }
    }
}

#[test]
fn metric_reader_paged_seconds_matches_metric_with_overlay() {
    let mut n = crate::test_support::Network::new(&[[0, 0], [0, 1000], [1000, 1000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    let g = n.build();
    let pool = crate::weight_cache::WeightPool::with_pages(4).unwrap();
    let base = Metric::lazy(&g, Params::builtin("safer", None).unwrap())
        .with_weight_pool(&pool)
        .with_overlay(Arc::new(Overlay::new(vec![(0, 1000.0), (1, 500.0)])));
    let mut reader = base.fast_reader();
    assert!(reader.is_paged());
    for de in 0..(g.n_edges() * 2) as u32 {
        assert_eq!(reader.weight(de).to_bits(), base.weight(de).to_bits());
        assert_eq!(reader.seconds(de).to_bits(), base.seconds(de).to_bits());
        assert_eq!(reader.weight_and_seconds(de).0.to_bits(), base.weight_and_seconds(de).0.to_bits());
        assert_eq!(reader.weight_and_seconds(de).1.to_bits(), base.weight_and_seconds(de).1.to_bits());
        assert_eq!(reader.usable(de), base.usable(de));
    }
}

#[test]
fn params_same_serialized_matches_json_value_and_edge_cases() {
    let names = [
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
    ];
    let models: Vec<Params> = names.iter().map(|n| Params::builtin(n, None).unwrap()).collect();
    for a in &models {
        for b in &models {
            let json_eq = serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap();
            assert_eq!(a.same_serialized(b), json_eq, "{} vs {}", a.rules, b.rules);
            let mut a_no_di = a.clone();
            let mut b_no_di = b.clone();
            a_no_di.distance_influence = 0.0;
            b_no_di.distance_influence = 0.0;
            let json_no_di_eq = serde_json::to_value(&a_no_di).unwrap() == serde_json::to_value(&b_no_di).unwrap();
            assert_eq!(a.same_except_distance_influence(b), json_no_di_eq);
        }
    }
    // Negative zero equals positive zero (matching JSON number semantics).
    let mut neg_zero = Params {
        right: -0.0,
        distance_influence: -0.0,
        ..Params::default()
    };
    neg_zero.class_dials[0] = -0.0;
    let mut pos_zero = Params {
        right: 0.0,
        distance_influence: 0.0,
        ..Params::default()
    };
    pos_zero.class_dials[0] = 0.0;
    assert!(neg_zero.same_serialized(&pos_zero));
    assert_eq!(serde_json::to_value(&neg_zero).unwrap(), serde_json::to_value(&pos_zero).unwrap());

    // `u_turn = INF` ("never allowed") equals `u_turn = INF`, not finite or NaN.
    let direct = Params::builtin("direct", None).unwrap();
    assert_eq!(direct.u_turn, INF);
    assert!(direct.same_serialized(&direct));
    let mut finite_u = direct.clone();
    finite_u.u_turn = 120.0;
    assert!(!direct.same_serialized(&finite_u));
    let mut nan_u = direct.clone();
    nan_u.u_turn = f32::NAN;
    assert!(!nan_u.same_serialized(&nan_u));
    assert!(!direct.same_serialized(&nan_u));
    let mut neg_inf_u = direct.clone();
    neg_inf_u.u_turn = f32::NEG_INFINITY;
    assert!(!neg_inf_u.same_serialized(&neg_inf_u));

    // `custom` is `#[serde(skip)]` so toggling it never changes serialized equality.
    let mut custom = direct.clone();
    custom.custom = true;
    assert!(direct.same_serialized(&custom));
    assert_eq!(serde_json::to_value(&direct).unwrap(), serde_json::to_value(&custom).unwrap());

    // Any non-finite value on a normal float field rejects equality (never matches NaN/Inf).
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let p = Params {
            right: bad,
            ..Params::default()
        };
        assert!(!p.same_serialized(&p), "non-finite right {bad} must compare false");
        let mut q = Params::default();
        q.class_dials[7] = bad;
        assert!(!q.same_serialized(&q), "non-finite class_dials {bad} must compare false");
        let mut r = Params::builtin("safer", None).unwrap();
        r.crossing_signal_radius = bad;
        assert_eq!(lowering(&r, &r, true), None);
    }

    // `same_except_distance_influence` ignores distance_influence only.
    let mut rung = Params::builtin("safer", None).unwrap();
    rung.distance_influence = 1600.0;
    assert!(Params::builtin("safer", None).unwrap().same_except_distance_influence(&rung));
    assert!(!Params::builtin("safer", None).unwrap().same_serialized(&rung));
    rung.park_factor = 1.5;
    assert!(!Params::builtin("safer", None).unwrap().same_except_distance_influence(&rung));

    // Mutating individual fields flips equality, matching JSON.
    let base = Params::builtin("safer", None).unwrap();
    let mut diff_dial = base.clone();
    diff_dial.class_dials[ALLEY] = 1.25;
    assert!(!base.same_serialized(&diff_dial));
    let mut diff_quiet = base.clone();
    diff_quiet.quiet_unmarked_crossings = !base.quiet_unmarked_crossings;
    assert!(!base.same_serialized(&diff_quiet));
    let mut diff_sidewalk = base.clone();
    diff_sidewalk.sidewalk_factor = 1.3;
    assert!(!base.same_serialized(&diff_sidewalk));
    let car = Params::builtin("car", None).unwrap();
    let mut diff_toll = car.clone();
    diff_toll.car_toll_priority = 0.5;
    assert!(!car.same_serialized(&diff_toll));
    assert!(!car.same_except_distance_influence(&diff_toll));
    let mut diff_ferry = car.clone();
    diff_ferry.car_ferry_priority = 0.5;
    assert!(!car.same_serialized(&diff_ferry));
    assert!(!car.same_except_distance_influence(&diff_ferry));
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut p = car.clone();
        p.car_toll_priority = bad;
        assert!(!p.same_serialized(&p));
        let mut q = car.clone();
        q.car_ferry_priority = bad;
        assert!(!q.same_serialized(&q));
    }
}

#[test]
fn stops_and_signals_within_dedup_edges() {
    use crate::test_support::Network;

    let make_graph = |flag: u16| {
        let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [0, 1000], [0, 10_000]]);
        n.edge(0, 1).way.level = kinds::BUSY;
        n.edge(1, 2).way.level = kinds::BUSY;
        n.edge(0, 3).way.level = kinds::QUIET;
        n.edge(3, 4).way.level = kinds::MODERATE;
        n.flags[1] = flag;
        n.build()
    };

    // Approach stop at node 1: marks busy junction 0 (~11.1m away, >= 3m) but not node 1 itself (< 3m).
    let g_approach = make_graph(kinds::N_STOP);
    let approach_bits = stops_within(&g_approach, 25.0, false);
    assert!(bit(&approach_bits, 0) && !bit(&approach_bits, 1) && !bit(&approach_bits, 3));
    let all_none = stops_within(&g_approach, 25.0, true);
    assert!(!bit(&all_none, 0) && !bit(&all_none, 1));

    // All-way stop at node 1: marks both busy nodes 0 and 1, ignores quiet-only node 3, and yields none for approach-only.
    let g_all = make_graph(kinds::N_STOP | kinds::N_STOP_ALL);
    let all_bits = stops_within(&g_all, 25.0, true);
    assert!(bit(&all_bits, 0) && bit(&all_bits, 1) && !bit(&all_bits, 3));
    let approach_none = stops_within(&g_all, 25.0, false);
    assert!(!bit(&approach_none, 0) && !bit(&approach_none, 1));

    // Signals at node 1: threshold drops to MODERATE, so node 3 (~15.7m away, MODERATE edge) is marked while distant node 4 stays unset.
    let g_sig = make_graph(kinds::N_SIGNALS);
    let sig_bits = signals_within(&g_sig, 25.0);
    assert!(bit(&sig_bits, 0) && bit(&sig_bits, 1) && bit(&sig_bits, 3) && !bit(&sig_bits, 4));
}

#[test]
fn filtered_turns_and_scalar_turns_match_with_busy_controls() {
    use crate::test_support::Network;

    let mut n = Network::new(&[[-1000, 0], [0, 0], [1000, 0], [0, -1000], [0, 1000]]);
    n.edge(0, 1);
    n.edge(1, 2).way.infra = kinds::INFRA_PROTECTED;
    let e_busy = n.edge(1, 3);
    e_busy.way.level = kinds::BUSY;
    e_busy.way.flags |= graph::W_ROUNDABOUT;
    let e_cross = n.edge(1, 4);
    e_cross.way.level = kinds::MODERATE;
    e_cross.way.flags2 |= graph::W2_CROSSING_SIGNALS;
    n.flags[1] = kinds::N_SIGNALS;
    let mut g = n.build();
    g.turn_bans = &[[0, 4]];

    for model in ["safer", "walk-chill", "explore"] {
        let p = Params::builtin(model, None).unwrap();
        let m = Metric::lazy(&g, p);
        let mut full = Vec::new();
        m.turns_from(0, &mut full);
        let mut filtered = Vec::new();
        m.turns_from_allowed(0, &mut filtered, |_, a| a != 2);
        for (&a, (&f_all, &f_flt)) in g.out_arcs(1).iter().zip(full.iter().zip(&filtered)) {
            assert_eq!(f_all.to_bits(), m.turn(0, a).to_bits(), "{model}: turns_from mismatch on arc {a}");
            let expected = if a == 2 { INF } else { m.turn(0, a) };
            assert_eq!(f_flt.to_bits(), expected.to_bits(), "{model}: turns_from_allowed mismatch on arc {a}");
        }
    }
}

#[test]
fn compare_mask_flags_control_lowering_bounds() {
    // Differing `rules` requires `t.custom == true`; `ignore_crossings` lets 0-crossing `direct` bound `safer`.
    let s = Params::builtin("direct", None).unwrap();
    let mut t = Params {
        u_turn: INF,
        protected_as_cycleway: false,
        ..Params::builtin("safer", None).unwrap()
    };
    assert_eq!(profile_lowering(&s, &t, true), None);
    t.custom = true;
    assert!(profile_lowering(&s, &t, true).is_some());
    assert!(lowering(&s, &t, true).is_some());

    // Without-turns source (`bike-blank`) can bound a turns-enabled custom target via `ignore_turns_flag`.
    let blank = Params::builtin("bike-blank", None).unwrap();
    assert_eq!(profile_lowering(&blank, &t, true), None);
    let mut t_turn_compat = Params {
        protected_as_cycleway: blank.protected_as_cycleway,
        ..t.clone()
    };
    t_turn_compat.custom = true;
    assert!(profile_lowering(&blank, &t_turn_compat, true).is_some());

    // `sides` is checked when `ignore_sides == false` (`profile_lowering`), ignored when `ignore_sides == true` (`lowering`).
    let walk_s = Params::builtin("walk-chill", None).unwrap();
    let walk_t = Params {
        sides: true,
        absent_side_factor: 2.0,
        ..walk_s.clone()
    };
    assert_eq!(profile_lowering(&walk_s, &walk_t, true), None);
    assert!(lowering(&walk_s, &walk_t, true).is_some());

    // Non-car `same_comparable` rejects mismatched car toll/ferry priorities.
    let mut diff_toll = s.clone();
    diff_toll.car_toll_priority = 0.5;
    assert_eq!(profile_lowering(&s, &diff_toll, false), None);
    let mut diff_ferry = s.clone();
    diff_ferry.car_ferry_priority = 0.5;
    assert_eq!(profile_lowering(&s, &diff_ferry, false), None);
}

#[test]
fn car_blank_and_toll_ferry_param_validation_and_overrides() {
    let blank = Params::builtin("car-blank", None).unwrap();
    assert_eq!(blank.rules, "car");
    assert_eq!(blank.car_turn_extra, 10.0);
    assert_eq!(blank.distance_influence, 20.0);
    assert_eq!(blank.car_toll_priority, 1.0);
    assert_eq!(blank.car_ferry_priority, 1.0);
    assert_eq!(blank.car_motorway_extra, 0.0);
    assert_eq!(blank.u_turn, 20.0);

    // Default 1.0 toll/ferry priorities are omitted in JSON, yet overrides still accept them.
    let car_json = serde_json::to_value(Params::builtin("car", None).unwrap()).unwrap();
    assert!(car_json.get("car_toll_priority").is_none());
    assert!(car_json.get("car_ferry_priority").is_none());
    let tuned = Params::builtin("car", Some(r#"{"car_toll_priority": 0.5, "car_ferry_priority": 2.0}"#)).unwrap();
    assert_eq!(tuned.car_toll_priority, 0.5);
    assert_eq!(tuned.car_ferry_priority, 2.0);
    let tuned_json = serde_json::to_value(&tuned).unwrap();
    assert_eq!(tuned_json.get("car_toll_priority").and_then(|v| v.as_f64()), Some(0.5));
    assert_eq!(tuned_json.get("car_ferry_priority").and_then(|v| v.as_f64()), Some(2.0));

    for bad in [
        r#"{"car_toll_priority": 0.0}"#,
        r#"{"car_toll_priority": -0.0}"#,
        r#"{"car_toll_priority": -0.5}"#,
        r#"{"car_ferry_priority": 0.0}"#,
        r#"{"car_ferry_priority": -1.0}"#,
    ] {
        assert!(Params::builtin("car", Some(bad)).is_err(), "expected Err for {bad}");
    }
}

#[test]
fn compute_car_scales_toll_ferry_and_class_dials_preserving_seconds() {
    use crate::car::{CAR_FERRY, CAR_TOLL, CarWay};
    use crate::kinds::RoadClass;
    use crate::test_support::Network;

    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [4000, 0], [5000, 0]]);
    n.edge(0, 1).way.road_class = RoadClass::Motorway as u8;
    n.edge(1, 2).way.road_class = RoadClass::Primary as u8;
    n.edge(2, 3).way.road_class = RoadClass::Secondary as u8;
    n.edge(3, 4).way.road_class = RoadClass::Residential as u8;
    n.edge(4, 5).way.road_class = RoadClass::Tertiary as u8;
    let mut g = n.build();
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 100,
                bwd: 100,
                flags: CAR_TOLL,
                _pad: 0,
            },
            CarWay {
                fwd: 80,
                bwd: 80,
                flags: CAR_FERRY,
                _pad: 0,
            },
            CarWay {
                fwd: 60,
                bwd: 0,
                flags: CAR_TOLL | CAR_FERRY,
                _pad: 0,
            },
            CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            },
        ]
        .into_boxed_slice(),
    );

    let base_p = Params::builtin("car", None).unwrap();
    let mut p = Params::builtin("car-no-highways", None).unwrap();
    p.car_toll_priority = 0.05;
    p.car_ferry_priority = 0.5;
    p.class_dials[RoadClass::Primary as usize] = 2.0;
    p.distance_influence = 20.0;

    let m_base = Metric::lazy(&g, base_p);
    for m in [Metric::lazy(&g, p.clone()), Metric::cached(&g, p.clone())] {
        // Motorway + CAR_TOLL + car_motorway_extra = 2.0
        let len0 = g.edge_len(0);
        let secs0 = m_base.seconds(0);
        let (w0, s0) = m.weight_and_seconds(0);
        assert_eq!(s0.to_bits(), secs0.to_bits());
        assert!((w0 - ((secs0 * 3.0) / 0.05 + len0 * 20.0 / 1000.0)).abs() < 1e-4);

        // Primary + CAR_FERRY + class_dial 2.0 -> effective priority 1.0
        let len1 = g.edge_len(1);
        let secs1 = m_base.seconds(2);
        let (w1, s1) = m.weight_and_seconds(2);
        assert_eq!(s1.to_bits(), secs1.to_bits());
        assert!((w1 - (secs1 + len1 * 20.0 / 1000.0)).abs() < 1e-4);

        // Secondary + CAR_TOLL | CAR_FERRY -> effective priority 0.025
        let len2 = g.edge_len(2);
        let secs2 = m_base.seconds(4);
        let (w2, s2) = m.weight_and_seconds(4);
        assert_eq!(s2.to_bits(), secs2.to_bits());
        assert!((w2 - (secs2 / (0.05 * 0.5) + len2 * 20.0 / 1000.0)).abs() < 1e-4);

        // One-way reverse (bwd == 0) and missing CarWay entry are closed.
        assert_eq!(m.weight_and_seconds(5), (INF, INF));
        assert_eq!(m.weight_and_seconds(8), (INF, INF));

        // Residential with neutral flags
        let len3 = g.edge_len(3);
        let secs3 = m_base.seconds(6);
        let (w3, s3) = m.weight_and_seconds(6);
        assert_eq!(s3.to_bits(), secs3.to_bits());
        assert!((w3 - (secs3 + len3 * 20.0 / 1000.0)).abs() < 1e-4);

        for de in [0, 2, 4, 6] {
            assert!(m.weight(de) >= g.edge_len((de >> 1) as usize) * m.min_per_m * (1.0 - 1e-6));
        }
    }

    // Non-positive runtime priority clamps affected stretches to INF while keeping others finite.
    let zero_toll = Metric::lazy(
        &g,
        Params {
            car_toll_priority: 0.0,
            ..Params::builtin("car", None).unwrap()
        },
    );
    assert_eq!(zero_toll.weight_and_seconds(0), (INF, INF));
    assert_eq!(zero_toll.weight_and_seconds(4), (INF, INF));
    assert!(zero_toll.weight(2).is_finite());
}

#[test]
fn car_lowering_parts_and_priority_max_edge_cases() {
    use super::lowering::{car_lowering_parts, car_priority_max};
    use crate::kinds::RoadClass;

    let car = Params::builtin("car", None).unwrap();
    let no_hw = Params::builtin("car-no-highways", None).unwrap();
    let fewer = Params::builtin("car-fewer-turns", None).unwrap();
    let safer = Params::builtin("safer", None).unwrap();

    // Cross-mode always fails.
    assert_eq!(lowering(&car, &safer, false), None);
    assert_eq!(lowering(&safer, &car, false), None);
    assert_eq!(profile_lowering(&car, &safer, false), None);

    // `car_priority_max` combines best effective class dial with >1 toll/ferry priorities.
    let mut boosted = no_hw.clone();
    boosted.class_dials[RoadClass::Motorway as usize] = 2.0; // 2 / (1 + 2) < 1
    boosted.class_dials[RoadClass::Primary as usize] = 3.0;
    boosted.car_toll_priority = 4.0;
    boosted.car_ferry_priority = 0.5;
    assert!((car_priority_max(&boosted) - 12.0).abs() < 1e-5);
    let expected_min = 1.0 / (crate::car::MAX_KMH / 3.6 * 12.0) + boosted.distance_influence / 1000.0;
    assert!((min_weight_per_m(&boosted) - expected_min).abs() < 1e-6);

    // `profile_lowering` forbids extra changes; `lowering` allows raising extras, or lowering for custom.
    assert_eq!(profile_lowering(&car, &no_hw, false), None);
    assert_eq!(lowering(&car, &no_hw, false), Some(1.0));
    assert_eq!(lowering(&no_hw, &car, false), None);
    let custom_car = Params { custom: true, ..car.clone() };
    let l_down_extra = lowering(&no_hw, &custom_car, false).unwrap();
    assert!((l_down_extra - 3.0).abs() < 1e-4, "{l_down_extra}");

    // Near-cancellation between increased `dt > ds` and `et > es` keeps the 1-ULP guard.
    let mut cancelled = no_hw.clone();
    cancelled.car_motorway_extra = 1.0;
    cancelled.class_dials[RoadClass::Motorway as usize] = 2.0;
    cancelled.custom = true;
    let l_cancel = lowering(&car, &cancelled, false).unwrap();
    assert!(l_cancel >= 1.0 && (l_cancel - 1.0).abs() < 1e-5, "{l_cancel}");

    // Turn parameters (`car_turn_per_km`, `car_turn_max`) when `with_turns = true`.
    let tighter_cap = Params {
        car_turn_max: 150.0,
        ..fewer.clone()
    };
    assert_eq!(lowering(&fewer, &tighter_cap, false), Some(1.0));
    assert_eq!(lowering(&fewer, &tighter_cap, true), Some(2.0));
    assert_eq!(profile_lowering(&fewer, &tighter_cap, true), Some((1.0, 2.0)));
    let uncapped = Params {
        car_turn_max: 0.0,
        ..fewer.clone()
    };
    assert_eq!(lowering(&uncapped, &fewer, true), None);

    // Distance influence lowering on `car-blank` when `bt * lp < bs`.
    let high_di = Params::builtin("car-blank", Some(r#"{"distance_influence": 40.0}"#)).unwrap();
    let low_di = Params::builtin("car-blank", None).unwrap();
    let (lp, stretch, turn) = car_lowering_parts(&high_di, &low_di, true, true, false).unwrap();
    assert_eq!((lp, turn), (1.0, 1.0));
    assert!(stretch > 1.4 && stretch < 1.5, "{stretch}");
    assert_eq!(lowering(&high_di, &low_di, true), Some(stretch));
    let (div, per_m) = bound(&high_di, &low_di, true).unwrap();
    assert!((div - stretch).abs() < 1e-6 && per_m == 0.0);

    // Non-positive toll/ferry priorities on `s` reject lowering.
    let zero_toll = Params { car_toll_priority: 0.0, ..car };
    assert_eq!(lowering(&zero_toll, &low_di, false), None);
}

#[test]
fn with_extra_overlay_saturates_overflowing_finite_sums_consistently() {
    let mut net = crate::test_support::Network::new(&[[0, 0], [10_000, 0]]);
    net.edge(0, 1);
    let g = net.build();
    let base = Metric::new(&g, Params::builtin("direct", None).unwrap());
    // When base has no overlay, duplicate overflowing finite extras must saturate to f32::MAX (not INF).
    let no_existing = base.with_extra_overlay([(0u32, f32::MAX * 0.75), (0u32, f32::MAX * 0.75)]);
    assert_eq!(no_existing.overlay.as_ref().unwrap().penalty(0), f32::MAX);
    assert!(no_existing.overlay.as_ref().unwrap().penalty(0).is_finite());

    // When base already has a finite overlay, adding an overflowing finite extra saturates identically.
    let with_existing = base
        .with_overlay(Arc::new(Overlay::with_blocked(vec![(0u32, f32::MAX * 0.75)], Vec::new())))
        .with_extra_overlay([(0u32, f32::MAX * 0.75)]);
    assert_eq!(with_existing.overlay.as_ref().unwrap().penalty(0), f32::MAX);
    assert!(with_existing.overlay.as_ref().unwrap().penalty(0).is_finite());

    // Hard blocked edges remain INF (never downgraded to f32::MAX).
    let with_hard = base
        .with_overlay(Arc::new(Overlay::with_blocked(Vec::new(), vec![0u32])))
        .with_extra_overlay([(0u32, 100.0)]);
    assert_eq!(with_hard.overlay.as_ref().unwrap().penalty(0), INF);
}

#[test]
fn char_priority_capped_convex_zero_double_count_and_walk_busy_threshold() {
    use crate::graph::{AREA_BUSY, AREA_VIBRANT, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT};
    use crate::test_support::{Network, attach_character};

    let mut net = Network::new(&[[0, 0], [5000, 0], [10_000, 0], [15_000, 0], [20_000, 0]]);
    // Edge 0: inactive in `.char`, but has AREA_VIBRANT bit (must NOT double-count when `.char` is loaded).
    net.edge(0, 1).area = AREA_VIBRANT;
    // Edge 1: maxed multi-channel in `.char` + AREA_VIBRANT.
    net.edge(1, 2).area = AREA_VIBRANT;
    // Edge 2: AREA_BUSY + AREA_VIBRANT, with `.char` vibrant=6/15 (0.40 -> qualifies as vibrant busy!).
    net.edge(2, 3).area = AREA_BUSY | AREA_VIBRANT;
    // Edge 3: AREA_BUSY + AREA_VIBRANT, with `.char` vibrant=5/15 (0.333) and food=7/15 (0.467) -> below threshold!
    net.edge(3, 4).area = AREA_BUSY | AREA_VIBRANT;
    let g_fallback = net.build();
    let mut g_char = g_fallback.clone();
    attach_character(
        &mut g_char,
        &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"],
        &[(1, &[15, 15, 15, 15, 0, 0]), (2, &[6, 0, 0, 0, 0, 0]), (3, &[5, 7, 7, 7, 0, 0])],
    );

    // 1. Zero double-count: vibrant_factor=1.5 vs char_factors[0]=1.5 produce identical weights on both graphs.
    let mut p_legacy = Params::builtin("direct", None).unwrap();
    p_legacy.vibrant_factor = 1.5;
    let mut p_char = Params::builtin("direct", None).unwrap();
    p_char.char_factors[CH_VIBRANT] = 1.5;
    for g in [&g_char, &g_fallback] {
        let m1 = Metric::new(g, p_legacy.clone());
        let m2 = Metric::new(g, p_char.clone());
        for e in 0..4 {
            assert_eq!(m1.weight(e * 2).to_bits(), m2.weight(e * 2).to_bits());
        }
    }
    // On `.char`-loaded graph, edge 0 is inactive in `.char`, so AREA_VIBRANT is NOT applied on top!
    let m_base = Metric::new(&g_char, Params::builtin("direct", None).unwrap());
    let m_vib = Metric::new(&g_char, p_char.clone());
    assert_eq!(m_vib.weight(0).to_bits(), m_base.weight(0).to_bits(), "1-bit fast exit ignores AREA_VIBRANT");
    // On `.areas`-only fallback, edge 0 DOES get vibrant fallback 1.5x.
    let m_fb_base = Metric::new(&g_fallback, Params::builtin("direct", None).unwrap());
    let m_fb_vib = Metric::new(&g_fallback, p_char);
    assert!(m_fb_vib.weight(0) < m_fb_base.weight(0));

    // 2. Convex boost formula & cap on edge 1 (s = 1.0 on nightlife=4, food=2, indie=2):
    // max_b = ln(4), sum_b = ln(4) + ln(2) + ln(2) => B = ln(4) + 0.35 * (2*ln(2)) = 2.7*ln(2) => exp(B) = 2^2.7 ≈ 6.498, capped at max(3.5, 4.0) = 4.0!
    let mut p_multi = Params::builtin("direct", None).unwrap();
    p_multi.char_factors[CH_NIGHTLIFE] = 4.0;
    p_multi.char_factors[CH_FOOD] = 2.0;
    p_multi.char_factors[CH_INDIE] = 2.0;
    let m_multi = Metric::new(&g_char, p_multi);
    assert!((m_multi.char_priority(1) - 4.0).abs() < 1e-5, "got {}", m_multi.char_priority(1));

    // Uncapped convex check with milder multipliers (nightlife=2.0, food=2.0 -> exp(ln(2) * 1.35) = 2^1.35 ≈ 2.5491 < 3.5).
    let mut p_mild = Params::builtin("direct", None).unwrap();
    p_mild.char_factors[CH_NIGHTLIFE] = 2.0;
    p_mild.char_factors[CH_FOOD] = 2.0;
    let m_mild = Metric::new(&g_char, p_mild);
    let expected_mild = 2.0f64.powf(1.35) as f32;
    assert!((m_mild.char_priority(1) - expected_mild).abs() < 1e-5, "got {}", m_mild.char_priority(1));

    // Negative avoidance: nightlife=0.25 at s=1.0 -> 0.25; at edge 2 (vibrant=6/15=0.4) with vibrant=0.25 -> 0.25^0.4.
    let mut p_avoid = Params::builtin("direct", None).unwrap();
    p_avoid.char_factors[CH_VIBRANT] = 0.25;
    let m_avoid = Metric::new(&g_char, p_avoid);
    let expected_avoid = 0.25f64.powf(6.0 / 15.0) as f32;
    assert!((m_avoid.char_priority(2) - expected_avoid).abs() < 1e-5);

    // 3. Walking AREA_BUSY threshold uses `.char` when present:
    // Edge 2 has vibrant=6/15 (0.40 >= 0.40) -> vibrant_busy_factor (0.8).
    // Edge 3 has vibrant=5/15 (0.333) & indie/nightlife/food=7/15 (0.467 < 0.50) -> beside_busy_factor (0.2).
    let mut p_walk = Params::builtin("walk-chill", None).unwrap();
    p_walk.vibrant_factor = 1.0; // isolate AREA_BUSY interaction
    let m_walk = Metric::new(&g_char, p_walk);
    assert!(
        m_walk.weight(4) < m_walk.weight(6) * 0.5,
        "edge 2 (vibrant=0.40) should pay vibrant_busy_factor (0.8) while edge 3 (below threshold) pays beside_busy_factor (0.2): {} vs {}",
        m_walk.weight(4),
        m_walk.weight(6)
    );
}

#[test]
fn params_normalize_and_validate_rejects_bad_character_configs() {
    // Reject built-in channel names inside `custom_char`.
    assert!(Params::builtin("direct", Some(r#"{"custom_char": [["vibrant", 2.0]]}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"custom_char": [["nightlife", 2.0]]}"#)).is_err());
    // Reject `char_max_boost` outside `1..=5`.
    assert!(Params::builtin("direct", Some(r#"{"char_max_boost": 5.5}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"char_max_boost": 0.8}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"char_max_boost": 5.0}"#)).is_ok());
    // Reject `vibrant_factor * char_factors[0]` overflow to infinity.
    assert!(Params::builtin("direct", Some(r#"{"vibrant_factor": 1e38, "char_factors": [1e38, 1, 1, 1, 1, 1]}"#)).is_err());
    // Reject duplicate custom_char entries and non-positive factors.
    assert!(Params::builtin("direct", Some(r#"{"custom_char": [["street_art", 2.0], ["street_art", 3.0]]}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"custom_char": [["street_art", 0.0]]}"#)).is_err());
    // Reject invalid char_tod_weights (wrong sum, negative, > 1.0).
    assert!(Params::builtin("direct", Some(r#"{"char_tod_weights": [0.5, 0.0, 0.0, 0.0]}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"char_tod_weights": [-0.1, 1.1, 0.0, 0.0]}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"char_tod_weights": [1.5, 0.0, 0.0, 0.0]}"#)).is_err());
    assert!(Params::builtin("direct", Some(r#"{"char_tod_weights": [0.25, 0.25, 0.25, 0.25]}"#)).is_ok());
}

#[test]
fn tod_clock_interpolation_is_continuous_across_midnight_and_sums_to_one() {
    // Exact centers.
    assert_eq!(tod_weights_for_local_time(8, 30), [1.0, 0.0, 0.0, 0.0]);
    assert_eq!(tod_weights_for_local_time(14, 0), [0.0, 1.0, 0.0, 0.0]);
    assert_eq!(tod_weights_for_local_time(19, 30), [0.0, 0.0, 1.0, 0.0]);
    assert_eq!(tod_weights_for_local_time(0, 30), [0.0, 0.0, 0.0, 1.0]);

    // Smooth midnight transition: 23:45 -> 00:00 -> 00:15 -> 00:30.
    let w_2345 = tod_weights_for_local_time(23, 45);
    let w_0000 = tod_weights_for_local_time(0, 0);
    let w_0015 = tod_weights_for_local_time(0, 15);
    let w_0030 = tod_weights_for_local_time(0, 30);
    assert!((w_2345[2] - 0.15).abs() < 1e-6 && (w_2345[3] - 0.85).abs() < 1e-6);
    assert!((w_0000[2] - 0.10).abs() < 1e-6 && (w_0000[3] - 0.90).abs() < 1e-6);
    assert!((w_0015[2] - 0.05).abs() < 1e-6 && (w_0015[3] - 0.95).abs() < 1e-6);
    assert_eq!(w_0030, [0.0, 0.0, 0.0, 1.0]);

    // Every minute of the 24-hour clock sums to 1.0, is nonnegative, has no -0.0,
    // and changes continuously minute-by-minute (including 23:59 -> 00:00).
    let mut prev = tod_weights_for_local_time(23, 59);
    for h in 0..24u8 {
        for m in 0..60u8 {
            let cur = tod_weights_for_local_time(h, m);
            let sum: f32 = cur.iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "{h:02}:{m:02} sum={sum}");
            for &x in &cur {
                assert!((0.0..=1.0).contains(&x) && x.to_bits() != (-0.0f32).to_bits());
            }
            let max_step = cur.iter().zip(&prev).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(max_step < 0.01, "discontinuity at {h:02}:{m:02}: {prev:?} -> {cur:?}");
            prev = cur;

            // Quantized 15-minute buckets also sum to 1.00 and collapse nearby minutes.
            let q = tod_weights_for_local_time_quantized(h, m);
            let qsum: f32 = q.iter().sum();
            assert!((qsum - 1.0).abs() < 1e-5, "quantized {h:02}:{m:02} sum={qsum}");
        }
    }
    assert_eq!(tod_weights_for_local_time_quantized(19, 28), tod_weights_for_local_time_quantized(19, 32));
}

#[test]
fn tod_weights_switch_between_morning_cafe_and_late_nightlife_leaving_waterfront_unaffected() {
    use crate::graph::{CH_VIBRANT, CH_WATERFRONT};
    use crate::search::Search;
    use crate::test_support::{Network, at, attach_character_with_tod};

    // Symmetric diamond with shared entry stem (0 -> 1):
    // North arm (1 -> 2 -> 3 -> 4): Cafe Row (vibrant=15, tod=[15, 13, 3, 0])
    // South arm (1 -> 5 -> 6 -> 4): Bar Row  (vibrant=15, tod=[0, 3, 13, 15])
    // Waterfront edge (4 -> 7): Waterfront (waterfront=15, tod=[0, 0, 0, 0])
    let nodes = [
        [-2000, 0],    // 0: start
        [0, 0],        // 1: split
        [2000, 3000],  // 2
        [8000, 3000],  // 3
        [10_000, 0],   // 4: rejoin
        [2000, -3000], // 5
        [8000, -3000], // 6
        [15_000, 0],   // 7: end
    ];
    let mut net = Network::new(&nodes);
    net.edge(0, 1); // 0: shared entry stem
    net.edge(1, 2); // 1: north approach
    net.edge(2, 3); // 2: Cafe Row
    net.edge(3, 4); // 3: north return
    net.edge(1, 5); // 4: south approach
    net.edge(5, 6); // 5: Bar Row
    net.edge(6, 4); // 6: south return
    net.edge(4, 7); // 7: Waterfront Promenade
    let mut g = net.build();
    attach_character_with_tod(
        &mut g,
        &["vibrant", "indie", "nightlife", "food", "culture", "waterfront"],
        &[(2, &[15, 0, 0, 15, 0, 0]), (5, &[15, 0, 15, 0, 0, 0]), (7, &[0, 0, 0, 0, 0, 15])],
        &[(2, [15, 13, 3, 0]), (5, [0, 3, 13, 15]), (7, [0, 0, 0, 0])],
    );

    let mut base = Params::builtin("direct", None).unwrap();
    base.distance_influence = 20.0;
    base.char_factors[CH_VIBRANT] = 3.0;
    base.char_factors[CH_WATERFRONT] = 3.0;

    let mut p_morning = base.clone();
    p_morning.char_tod_weights = Some(tod_weights_for_local_time_quantized(9, 0));
    let mut p_late = base.clone();
    p_late.char_tod_weights = Some(tod_weights_for_local_time_quantized(23, 0));

    let m_base = Metric::new(&g, base);
    let m_morning = Metric::new(&g, p_morning);
    let m_late = Metric::new(&g, p_late);

    let (src, dst) = (at(&g, 0, 0.5), at(&g, 7, 0.5));
    let r_morning = Search::new(&g).route(&g, &m_morning, &src, &dst).unwrap();
    let r_late = Search::new(&g).route(&g, &m_late, &src, &dst).unwrap();

    // At 09:00, route takes Cafe Row (edge 2), NOT Bar Row (edge 5).
    assert!(
        r_morning.des.iter().any(|&de| (de >> 1) == 2),
        "expected Cafe Row at 09:00: {:?}",
        r_morning.des
    );
    assert!(!r_morning.des.iter().any(|&de| (de >> 1) == 5));

    // At 23:00 on the exact same graph, route switches to Bar Row (edge 5), NOT Cafe Row (edge 2).
    assert!(r_late.des.iter().any(|&de| (de >> 1) == 5), "expected Bar Row at 23:00: {:?}", r_late.des);
    assert!(!r_late.des.iter().any(|&de| (de >> 1) == 2));

    // Waterfront edge (edge 7) stays 100% unattenuated regardless of time of day!
    assert_eq!(m_morning.char_priority(7).to_bits(), m_base.char_priority(7).to_bits());
    assert_eq!(m_late.char_priority(7).to_bits(), m_base.char_priority(7).to_bits());
    assert!((m_late.char_priority(7) - 3.0).abs() < 1e-5);
}

#[test]
fn wide_tertiary_and_car_free_streets_pricing_bounds_and_explain() {
    use crate::graph::{WF_BUS_BIKE, WF_CAR_FREE};
    use crate::kinds::RoadClass;
    use crate::route::assemble;
    use crate::search::{Search, Snap};
    use crate::test_support::Network;

    // 0->1: 2-lane tertiary (moderate)
    // 1->2: 4-lane tertiary (moderate, unprotected)
    // 2->3: 4-lane tertiary with protected lane
    // 3->4: car-free bus+bike street (living_street)
    // 4->5: pure car-free secondary street (4 lanes, 70 km/h posted)
    // 5->6: car-free bus+bike primary on quiet bike route
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [4000, 0], [5000, 0], [6000, 0]]);
    let e0 = n.edge(0, 1);
    e0.way.road_class = RoadClass::Tertiary as u8;
    e0.way.lanes = 2;
    e0.way.level = kinds::MODERATE;

    let e1 = n.edge(1, 2);
    e1.way.road_class = RoadClass::Tertiary as u8;
    e1.way.lanes = 4;
    e1.way.level = kinds::MODERATE;

    let e2 = n.edge(2, 3);
    e2.way.road_class = RoadClass::Tertiary as u8;
    e2.way.lanes = 4;
    e2.way.level = kinds::MODERATE;
    e2.way.infra = kinds::INFRA_PROTECTED;

    let e3 = n.edge(3, 4);
    e3.way.road_class = RoadClass::LivingStreet as u8;
    e3.way.level = kinds::QUIET;

    let e4 = n.edge(4, 5);
    e4.way.road_class = RoadClass::Secondary as u8;
    e4.way.lanes = 4;
    e4.way.maxspeed_fwd = 70.0;
    e4.way.maxspeed_bwd = 70.0;
    e4.way.level = kinds::QUIET;

    let e5 = n.edge(5, 6);
    e5.way.road_class = RoadClass::Primary as u8;
    e5.way.lanes = 4;
    e5.way.bike_net = 1;
    e5.way.level = kinds::QUIET;

    let mut g = n.build();
    g.way_flags = Box::leak(vec![0, 0, 0, WF_CAR_FREE | WF_BUS_BIKE, WF_CAR_FREE, WF_CAR_FREE | WF_BUS_BIKE].into_boxed_slice());

    let safer = Params::builtin("safer", None).unwrap();
    assert_eq!(safer.wide_tertiary_factor, 0.54);
    let m = Metric::lazy(&g, safer.clone());
    // 4-lane unprotected tertiary costs strictly more than 2-lane tertiary; protected stays cheap.
    assert!(m.weight(2) > m.weight(0), "4-lane {} vs 2-lane {}", m.weight(2), m.weight(0));
    assert!(m.weight(4) < m.weight(0), "protected 4-lane {} vs 2-lane {}", m.weight(4), m.weight(0));
    // Pure car-free beats bus+bike car-free; both beat 4-lane unprotected tertiary.
    assert!(m.weight(8) < m.weight(6), "pure {} vs bus+bike {}", m.weight(8), m.weight(6));
    assert!(m.weight(6) < m.weight(2), "bus+bike {} vs 4-lane tertiary {}", m.weight(6), m.weight(2));
    // Bike route bonus still applies on quiet car-free streets.
    assert!(m.weight(10) < m.weight(6), "car-free bike route {} vs plain {}", m.weight(10), m.weight(6));

    // Explore skips primary/secondary cuts on car-free streets.
    let explore = Params::builtin("explore", None).unwrap();
    let me = Metric::lazy(&g, explore.clone());
    let mut g_no_cf = g.clone();
    g_no_cf.way_flags = &[0, 0, 0, 0, 0, 0];
    let me_plain = Metric::lazy(&g_no_cf, explore.clone());
    assert!(me.weight(8) < me_plain.weight(8), "car-free secondary in explore");
    assert!(me.weight(10) < me_plain.weight(10), "car-free primary in explore");

    // Modifiers (new_rider on secondary, cargo on primary/fast road) and fast_road_factor skip car-free streets.
    let nr = Metric::lazy(
        &g,
        Params {
            new_rider: true,
            ..safer.clone()
        },
    );
    assert_eq!(nr.weight(8), m.weight(8), "new_rider spares car-free secondary");
    let fast = Metric::lazy(
        &g,
        Params {
            fast_road_factor: 0.2,
            ..safer.clone()
        },
    );
    assert_eq!(fast.weight(8), m.weight(8), "fast_road_factor spares car-free 4-lane road");
    let cargo = Metric::lazy(&g, Params { cargo: true, ..safer.clone() });
    let cargo_no_cf = Metric::lazy(&g_no_cf, Params { cargo: true, ..safer.clone() });
    assert!(cargo.weight(10) < cargo_no_cf.weight(10), "cargo spares car-free primary");

    // Serialization compatibility: non-safer models omit wide_tertiary_factor; overrides work on both.
    for model in ["direct", "explore", "walk-direct", "car"] {
        let p = Params::builtin(model, None).unwrap();
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("wide_tertiary_factor").is_none(), "{model} should omit neutral default");
    }
    assert_eq!(
        Params::builtin("direct", Some(r#"{"wide_tertiary_factor": 0.5}"#))
            .unwrap()
            .wide_tertiary_factor,
        0.5
    );
    assert_eq!(
        Params::builtin("safer", Some(r#"{"wide_tertiary_factor": 1.0}"#)).unwrap().wide_tertiary_factor,
        1.0
    );
    assert!(Params::builtin("safer", Some(r#"{"wide_tertiary_factor": -0.1}"#)).is_err());

    // Pre-3.5.3 Safer weights (deserialized without wide_tertiary_factor -> 1.0) bound Safer at λ = 1.
    let mut old_json = serde_json::to_value(&safer).unwrap();
    old_json.as_object_mut().unwrap().remove("wide_tertiary_factor");
    let old_safer: Params = serde_json::from_value(old_json).unwrap();
    assert_eq!(old_safer.wide_tertiary_factor, 1.0);
    assert_eq!(bound(&old_safer, &safer, true), Some((1.0, 0.0)));
    let (rev_div, _) = bound(&safer, &old_safer, true).unwrap();
    assert!(rev_div >= 1.0 / 0.54 - 1e-5, "{rev_div}");

    // LMDI explain reconciliation across 4-lane tertiaries, car-free streets, and modifiers.
    let src = Snap {
        edge: 0,
        frac: 0.0,
        point: g.coord(0),
        seg: 0,
        dist_m: 0.0,
        original: None,
        dir: None,
    };
    let dst = Snap {
        edge: 5,
        frac: 1.0,
        point: g.coord(6),
        seg: 0,
        dist_m: 0.0,
        original: None,
        dir: None,
    };
    for exp_params in [
        safer.clone(),
        Params {
            new_rider: true,
            ..safer.clone()
        },
        Params { cargo: true, ..safer.clone() },
        Params {
            fast_road_factor: 0.25,
            ..safer.clone()
        },
        explore.clone(),
    ] {
        let em = Metric::lazy(&g, exp_params);
        let found = Search::new(&g).route(&g, &em, &src, &dst).unwrap();
        let route = assemble(&g, &em, &found, &src, &dst);
        let exp = explain_route(&g, &em, &route);
        let err = (exp.physical_duration + exp.total_penalty - exp.generalized_cost).abs();
        assert!(err <= 0.15, "explain failed reconciliation: err={err} exp={exp:?}");
        let route_err = (exp.generalized_cost - f64::from(found.weight)).abs();
        assert!(route_err <= 0.15, "explain generalized_cost != found.weight: err={route_err}");
    }

    // Soundness check: lowering/bound and min_weight_per_m never overestimate any stretch across models.
    let models = [
        old_safer,
        safer.clone(),
        Params::builtin("direct", None).unwrap(),
        explore,
        Params {
            custom: true,
            ..Params::builtin("bike-blank", None).unwrap()
        },
        Params {
            custom: true,
            fast_road_factor: 0.5,
            ..safer.clone()
        },
    ];
    for s in &models {
        let ms = Metric::lazy(&g, s.clone());
        for de in 0..g.n_edges() as u32 * 2 {
            let len = g.edge_len((de >> 1) as usize);
            assert!(ms.weight(de) + 1e-3 >= min_weight_per_m(s) * len, "min_weight_per_m overestimated on de={de}");
        }
        for t in &models {
            if let Some((div, per_m)) = bound(s, t, false) {
                let mt = Metric::lazy(&g, t.clone());
                for de in 0..g.n_edges() as u32 * 2 {
                    let len = g.edge_len((de >> 1) as usize);
                    let est = ms.weight(de) / div + len * per_m;
                    assert!(
                        mt.weight(de) + 1e-3 >= est,
                        "bound overestimated: s={} t={} de={de}: {} < {est}",
                        s.rules,
                        t.rules,
                        mt.weight(de)
                    );
                }
            }
        }
    }
}

#[test]
fn exact_dominance_covers_positive_negative_and_edge_turn_invariants() {
    use crate::car::{CAR_FERRY, CAR_TOLL, CarWay};
    use crate::kinds::RoadClass;
    use crate::preferences::{Modifiers, Preferences, finish, start};
    use crate::test_support::Network;

    let safer = Params::builtin("safer", None).unwrap();
    let direct = Params::builtin("direct", None).unwrap();
    let explore = Params::builtin("explore", None).unwrap();
    let scofflaw = Params::builtin("scofflaw", None).unwrap();
    let car = Params::builtin("car", None).unwrap();
    let car_no_hw = Params::builtin("car-no-highways", None).unwrap();
    let car_fewer = Params::builtin("car-fewer-turns", None).unwrap();
    let mut walk_direct = Params::builtin("walk-direct", None).unwrap();
    let walk_direct_sided = walk_direct.clone();
    walk_direct.sides = false;

    let apply_pref = |mode: &str, profile: &str, prefs: &str, mods: Modifiers| {
        let (m, s, base) = start(mode, Some(profile)).unwrap();
        let pm = crate::preferences::Mode::from_name(m).unwrap();
        let p = Preferences::parse(pm, prefs).unwrap();
        finish(m, s, &base, p, mods).unwrap().params
    };

    // --- Positive cases ---
    let car_tolls = apply_pref(
        "car",
        "fastest",
        "{}",
        Modifiers {
            avoid_tolls: true,
            ..Modifiers::default()
        },
    );
    let car_ferries = apply_pref(
        "car",
        "fastest",
        "{}",
        Modifiers {
            avoid_ferries: true,
            ..Modifiers::default()
        },
    );
    let car_both = apply_pref(
        "car",
        "fastest",
        "{}",
        Modifiers {
            avoid_tolls: true,
            avoid_ferries: true,
            ..Modifiers::default()
        },
    );
    let car_motorways_low = apply_pref("car", "fastest", r#"{"motorways": 0.25}"#, Modifiers::default());
    let car_hills_avoid = Params {
        hills: "avoid".into(),
        hills_strength: 1.0,
        ..car.clone()
    };
    let car_turn_extra = Params {
        car_turn_extra: 10.0,
        ..car.clone()
    };
    let safer_new_rider = apply_pref(
        "bike",
        "safer",
        "{}",
        Modifiers {
            new_rider: true,
            ..Modifiers::default()
        },
    );
    let safer_parks_low = apply_pref("bike", "safer", r#"{"parks": 0.5}"#, Modifiers::default());
    let safer_busy_low = apply_pref("bike", "safer", r#"{"busy": 0.5}"#, Modifiers::default());
    let safer_primary_low = apply_pref("bike", "safer", r#"{"primary": 0.5}"#, Modifiers::default());
    let safer_fast_low = apply_pref("bike", "safer", r#"{"fastRoads": 0.5}"#, Modifiers::default());
    let safer_wide_tert = Params {
        wide_tertiary_factor: 0.3,
        ..safer.clone()
    };
    let safer_busy_grade = Params {
        busy_grade: 0.7,
        ..safer.clone()
    };
    let safer_custom_char_low = Params {
        custom_char: vec![("cafe".into(), 0.5)],
        ..safer.clone()
    };
    let safer_crossings_low = apply_pref("bike", "safer", r#"{"crossings": 0.5}"#, Modifiers::default());
    let safer_turns_low = apply_pref("bike", "safer", r#"{"turns": 0.5}"#, Modifiers::default());
    let direct_parks_low = apply_pref("bike", "direct", r#"{"parks": 0.5}"#, Modifiers::default());
    let explore_waterfront_low = apply_pref("bike", "explore", r#"{"waterfront": 0.5}"#, Modifiers::default());
    let mut walk_parks_low = apply_pref("walk", "direct", r#"{"parks": 0.5}"#, Modifiers::default());
    walk_parks_low.sides = false;
    let mut walk_busy_low = apply_pref("walk", "direct", r#"{"busy": 0.5}"#, Modifiers::default());
    walk_busy_low.sides = false;

    for (label, base, req, want_same_turns) in [
        ("car+avoidTolls", &car, &car_tolls, true),
        ("car+avoidFerries", &car, &car_ferries, true),
        ("car+avoidTolls+avoidFerries", &car, &car_both, true),
        ("car+motorways:0.25", &car, &car_motorways_low, true),
        ("car->car-no-highways", &car, &car_no_hw, true),
        ("car+hills:avoid", &car, &car_hills_avoid, true),
        ("car+car_turn_extra", &car, &car_turn_extra, false),
        ("safer+newRider", &safer, &safer_new_rider, true),
        ("safer+parks:0.5", &safer, &safer_parks_low, true),
        ("safer+busy:0.5", &safer, &safer_busy_low, true),
        ("safer+primary:0.5", &safer, &safer_primary_low, true),
        ("safer+fastRoads:0.5", &safer, &safer_fast_low, true),
        ("safer+wide_tertiary_factor", &safer, &safer_wide_tert, true),
        ("safer+busy_grade:0.7", &safer, &safer_busy_grade, true),
        ("safer+custom_char:0.5", &safer, &safer_custom_char_low, true),
        ("safer+crossings:0.5", &safer, &safer_crossings_low, false),
        ("safer+turns:0.5", &safer, &safer_turns_low, false),
        ("direct+parks:0.5", &direct, &direct_parks_low, true),
        ("explore+waterfront:0.5", &explore, &explore_waterfront_low, true),
        ("walk-direct+parks:0.5", &walk_direct, &walk_parks_low, true),
        ("walk-direct+busy:0.5", &walk_direct, &walk_busy_low, true),
    ] {
        let dom = exact_dominance(base, req).unwrap_or_else(|| panic!("{label}: expected Some"));
        assert_eq!(dom.turns_identical, want_same_turns, "{label}: turns_identical mismatch");
        assert!(is_penalty_only_over(base, req), "{label}");
    }

    // --- Negative cases (MUST return None) ---
    let safer_parks_hi = apply_pref("bike", "safer", r#"{"parks": 2}"#, Modifiers::default());
    let safer_busy_hi = apply_pref("bike", "safer", r#"{"busy": 2}"#, Modifiers::default());
    let safer_detour_tight = apply_pref("bike", "safer", r#"{"detour": 0.5}"#, Modifiers::default());
    let safer_detour_loose = apply_pref("bike", "safer", r#"{"detour": 2}"#, Modifiers::default());
    let safer_hills_avoid = apply_pref("bike", "safer", r#"{"hills": 0.2}"#, Modifiers::default());
    let safer_hills_seek = apply_pref("bike", "safer", r#"{"hills": 5}"#, Modifiers::default());
    let safer_cargo = apply_pref(
        "bike",
        "safer",
        "{}",
        Modifiers {
            cargo: true,
            ..Modifiers::default()
        },
    );
    let safer_alleys = Params {
        prefer_alleys: true,
        ..safer.clone()
    };
    let safer_custom_char_hi = Params {
        custom_char: vec![("cafe".into(), 2.0)],
        ..safer.clone()
    };
    let car_motorways_hi = apply_pref("car", "fastest", r#"{"motorways": 2}"#, Modifiers::default());
    let mut car_zero_motorway = car.clone();
    car_zero_motorway.class_dials[RoadClass::Motorway as usize] = 0.0;
    let car_no_uturn = Params { u_turn: INF, ..car.clone() };
    let mut walk_step_free = walk_direct.clone();
    walk_step_free.step_free = true;
    let mut walk_no_slopes = walk_direct.clone();
    walk_no_slopes.walk_slopes = false;
    let mut walk_quiet_cross = walk_direct.clone();
    walk_quiet_cross.quiet_unmarked_crossings = true;
    // Foot `walk_crossing` early-return guard: base charges angle turns, req adds walk crossing.
    let foot_angle_base = Params {
        right: 10.0,
        left: 10.0,
        cross_busy: 0.0,
        cross_busy_light: 0.0,
        cross_moderate: 0.0,
        ..walk_direct.clone()
    };
    let foot_angle_req = Params {
        cross_busy: 5.0,
        ..foot_angle_base.clone()
    };
    // Bike `cross_moderate && cost == 0.0` guard: base has cross_busy = 0, cross_moderate = 8.
    let bike_mod_base = Params {
        cross_busy: 0.0,
        cross_busy_light: 0.0,
        cross_moderate: 8.0,
        ..safer.clone()
    };
    let bike_mod_req = Params {
        cross_busy: 5.0,
        ..bike_mod_base.clone()
    };
    // Character TOD guard: different TOD weights when base has positive urban boost.
    let explore_tod_a = Params {
        char_tod_weights: Some([1.0, 0.0, 0.0, 0.0]),
        ..explore.clone()
    };
    let explore_tod_b = Params {
        char_tod_weights: Some([0.0, 0.0, 1.0, 0.0]),
        char_factors: [1.2, 1.0, 1.0, 1.0, 1.25, 1.6],
        ..explore.clone()
    };

    for (label, base, req) in [
        ("safer+parks:2", &safer, &safer_parks_hi),
        ("safer+busy:2", &safer, &safer_busy_hi),
        ("safer+detour:0.5 (higher dist_inf)", &safer, &safer_detour_tight),
        ("safer+detour:2 (lower dist_inf)", &safer, &safer_detour_loose),
        ("safer+hills:avoid (boosts flat/res)", &safer, &safer_hills_avoid),
        ("safer+hills:seek", &safer, &safer_hills_seek),
        ("safer+cargo", &safer, &safer_cargo),
        ("safer+prefer_alleys", &safer, &safer_alleys),
        ("safer+custom_char:2", &safer, &safer_custom_char_hi),
        ("safer->scofflaw", &safer, &scofflaw),
        ("direct->safer (different rules)", &direct, &safer),
        ("car+motorways:2", &car, &car_motorways_hi),
        ("car->car-fewer-turns (car_turn_per_km>0)", &car, &car_fewer),
        ("car+class_dial==0 (breaks car::Ends)", &car, &car_zero_motorway),
        ("car+u_turn==INF (breaks car::Ends)", &car, &car_no_uturn),
        ("walk-direct sided", &walk_direct, &walk_direct_sided),
        ("walk-direct+step_free", &walk_direct, &walk_step_free),
        ("walk-direct+walk_slopes=false", &walk_direct, &walk_no_slopes),
        ("walk-direct+quiet_unmarked_crossings", &walk_direct, &walk_quiet_cross),
        ("foot walk_crossing early return", &foot_angle_base, &foot_angle_req),
        ("bike cross_moderate cost==0 guard", &bike_mod_base, &bike_mod_req),
        ("explore different char_tod_weights", &explore_tod_a, &explore_tod_b),
        ("bike->car cross-mode", &safer, &car),
        ("bike->walk cross-mode", &safer, &walk_direct),
    ] {
        assert!(exact_dominance(base, req).is_none(), "{label}: must return None");
    }

    // --- Brute-force edge + turn verification on a rich synthetic graph ---
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_010_000],
        [-899_990_000, 379_990_000],
        [-899_970_000, 380_000_000],
    ]);
    n.flags[1] = kinds::N_SIGNALS;
    n.flags[2] = kinds::N_STOP;
    let e0 = n.edge(0, 1);
    e0.way.road_class = RoadClass::Secondary as u8;
    e0.way.level = kinds::BUSY;
    e0.way.lanes = 4;
    e0.way.maxspeed_fwd = 65.0;
    e0.area = graph::AREA_PARK | graph::AREA_BUSY | graph::AREA_VIBRANT | (8 << graph::AREA_SIGHT_SHIFT);
    let e1 = n.edge(1, 2);
    e1.way.road_class = RoadClass::Tertiary as u8;
    e1.way.level = kinds::MODERATE;
    e1.way.lanes = 4;
    let e2 = n.edge(1, 3);
    e2.way.road_class = RoadClass::Primary as u8;
    e2.way.level = kinds::BUSY;
    let e3 = n.edge(1, 4);
    e3.way.road_class = RoadClass::Cycleway as u8;
    e3.area = graph::AREA_PARK;
    let e4 = n.edge(2, 5);
    e4.way.road_class = RoadClass::Motorway as u8;
    let mut g = n.build();
    let car_ways = vec![
        CarWay {
            fwd: 50,
            bwd: 50,
            flags: CAR_TOLL,
            _pad: 0,
        },
        CarWay {
            fwd: 40,
            bwd: 40,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 60,
            bwd: 60,
            flags: CAR_FERRY,
            _pad: 0,
        },
        CarWay {
            fwd: 0,
            bwd: 0,
            flags: 0,
            _pad: 0,
        },
        CarWay {
            fwd: 110,
            bwd: 110,
            flags: 0,
            _pad: 0,
        },
    ];
    g.car_ways = Box::leak(car_ways.into_boxed_slice());

    let pairs: &[(&Params, &Params)] = &[
        (&car, &car_tolls),
        (&car, &car_ferries),
        (&car, &car_both),
        (&car, &car_motorways_low),
        (&car, &car_no_hw),
        (&car, &car_hills_avoid),
        (&car, &car_turn_extra),
        (&safer, &safer_new_rider),
        (&safer, &safer_parks_low),
        (&safer, &safer_busy_low),
        (&safer, &safer_primary_low),
        (&safer, &safer_fast_low),
        (&safer, &safer_wide_tert),
        (&safer, &safer_busy_grade),
        (&safer, &safer_crossings_low),
        (&safer, &safer_turns_low),
        (&direct, &direct_parks_low),
        (&explore, &explore_waterfront_low),
        (&walk_direct, &walk_parks_low),
        (&walk_direct, &walk_busy_low),
    ];
    for &(b, r) in pairs {
        let dom = exact_dominance(b, r).expect("pair must dominate");
        let mb = Metric::lazy(&g, b.clone());
        let mr = Metric::lazy(&g, r.clone());
        for de in 0..(g.n_edges() as u32 * 2) {
            let wb = mb.weight(de);
            let wr = mr.weight(de);
            if wb == INF {
                assert_eq!(wr, INF, "INF => INF violated on de={de}");
            } else {
                assert!(wr >= wb, "w_req ({wr}) < w_base ({wb}) on de={de}");
            }
        }
        for v in 0..g.n_nodes() as u32 {
            let arcs = g.out_arcs(v);
            for &a in arcs {
                let de_in = a ^ 1;
                for &de_out in arcs {
                    let tb = mb.turn(de_in, de_out);
                    let tr = mr.turn(de_in, de_out);
                    if tb == INF {
                        assert_eq!(tr, INF, "turn INF => INF violated at v={v}");
                    } else {
                        assert!(tr >= tb, "turn_req ({tr}) < turn_base ({tb}) at v={v}");
                    }
                    if dom.turns_identical {
                        assert_eq!(tr.to_bits(), tb.to_bits(), "turns_identical violated at v={v}");
                    }
                }
            }
        }
    }
}

#[test]
fn exact_dominance_rejects_adversarial_edge_cases() {
    // 1A. Foot walk_crossing early return bypassing straight-on cross_busy.
    let mut foot_a = Params::builtin("walk-direct", None).unwrap();
    foot_a.turns = true;
    foot_a.cross_busy = 60.0;
    foot_a.cross_moderate = 0.0;
    let mut foot_a_req = foot_a.clone();
    foot_a_req.cross_moderate = 20.0;
    assert!(exact_dominance(&foot_a, &foot_a_req).is_none());

    // 1B. Foot walk_crossing early return bypassing straight-on cross_moderate.
    let mut foot_b = Params::builtin("walk-direct", None).unwrap();
    foot_b.turns = true;
    foot_b.cross_busy = 0.0;
    foot_b.cross_moderate = 20.0;
    let mut foot_b_req = foot_b.clone();
    foot_b_req.cross_busy = 5.0;
    assert!(exact_dominance(&foot_b, &foot_b_req).is_none());

    // 2. Car f32::MAX overflow guards (preventing `compute_car` INF flips).
    let car = Params::builtin("car", None).unwrap();
    let mut car_tiny_toll = car.clone();
    car_tiny_toll.car_toll_priority = 1e-38;
    assert!(exact_dominance(&car, &car_tiny_toll).is_none());
    let mut car_huge_mw = car.clone();
    car_huge_mw.car_motorway_extra = f32::MAX;
    assert!(exact_dominance(&car, &car_huge_mw).is_none());
    let mut car_huge_hills = car.clone();
    car_huge_hills.hills = "avoid".into();
    car_huge_hills.hills_strength = f32::MAX;
    assert!(exact_dominance(&car, &car_huge_hills).is_none());

    // 3. Bike cross_busy * cross_stop_*_factor f32 underflow to 0.0 suppressing cross_moderate.
    let mut bike_u = Params::builtin("safer", None).unwrap();
    bike_u.bike_crossings = true;
    bike_u.cross_moderate = 8.0;
    bike_u.cross_busy = 1e-30;
    bike_u.cross_stop_all_factor = 1e-20;
    let mut bike_u_req = bike_u.clone();
    bike_u_req.cross_busy = 1.0;
    bike_u_req.cross_stop_all_factor = 1.0;
    assert!(exact_dominance(&bike_u, &bike_u_req).is_none());
}

#[test]
fn busy_grade_and_foot_places_vibrant_lowering_edge_cases() {
    use crate::kinds::{BUSY, MAX_BUSY_SEVERITY, RoadClass};
    use crate::test_support::Network;

    let safer = Params::builtin("safer", None).unwrap();
    // 1. Bike busy_grade rise is bounded by (t_g / s_g)^MAX_BUSY_SEVERITY and does not loosen exact_dominance.
    let safer_ungraded = Params {
        busy_grade: 1.0,
        ..safer.clone()
    };
    let expected = ((1.0f64 / 0.9f64).powf(f64::from(MAX_BUSY_SEVERITY)) * (1.0 + 1e-6)) as f32;
    let l = lowering(&safer, &safer_ungraded, true).expect("safer bounds ungraded safer");
    assert!((l - expected).abs() < 1e-5, "got {l}, expected {expected}");
    assert!(exact_dominance(&safer, &safer_ungraded).is_none(), "exact_dominance must stay strict");

    // 2. busy_grade_rise multiplies only `busy`, not `moderate` (for custom / any_pair).
    let mut t_mod = safer.clone();
    t_mod.busy_grade = 0.95;
    t_mod.moderate_factor = 1.0; // rise = 1.0 / 0.75 = 1.3333
    t_mod.custom = true;
    let expected_bg = ((0.95f64 / 0.9f64).powf(f64::from(MAX_BUSY_SEVERITY)) * (1.0 + 1e-6)) as f32;
    assert!((lowering(&safer, &t_mod, true).unwrap() - expected_bg.max(1.0 / 0.75)).abs() < 1e-5);

    // 3. Invalid / zero / overflow busy_grade cases return None; clamped >= 1.0 stays 1.0; foot ignores busy_grade.
    let s_zero = Params {
        busy_grade: 0.0,
        ..safer.clone()
    };
    assert_eq!(lowering(&s_zero, &safer_ungraded, false), None);
    assert_eq!(lowering(&s_zero, &s_zero, false), Some(1.0));
    let s_neg = Params {
        busy_grade: -0.5,
        ..safer.clone()
    };
    assert_eq!(lowering(&s_neg, &safer_ungraded, false), None);
    let s_tiny = Params {
        busy_grade: 1e-10,
        ..safer.clone()
    };
    assert_eq!(lowering(&s_tiny, &safer_ungraded, false), None, "overflow must return None");
    // Tiny positive `s.busy_grade` where `s_g^MAX_BUSY_SEVERITY` underflows, goes subnormal,
    // or can overflow `secs / pr_s` to `INF` must be rejected.
    for (sg, tg) in [(1e-8f32, 1e-6f32), (5e-8, 1e-6), (1e-6, 1.0)] {
        let s_small = Params {
            busy_grade: sg,
            ..safer.clone()
        };
        let t_larger = Params {
            busy_grade: tg,
            ..safer.clone()
        };
        assert_eq!(lowering(&s_small, &t_larger, false), None, "tiny s_g={sg} -> t_g={tg} must return None");
        assert_eq!(
            lowering(&s_small, &t_larger, true),
            None,
            "tiny s_g={sg} -> t_g={tg} (with turns) must return None"
        );
    }
    let s_nan = Params {
        busy_grade: f32::NAN,
        ..safer.clone()
    };
    assert_eq!(lowering(&s_nan, &safer_ungraded, false), None);
    assert_eq!(lowering(&safer, &s_nan, false), None);
    let s_over = Params {
        busy_grade: 1.5,
        ..safer.clone()
    };
    let t_over = Params {
        busy_grade: 2.0,
        ..safer.clone()
    };
    assert_eq!(lowering(&s_over, &t_over, true), Some(1.0));

    let walk_s = Params {
        busy_grade: 0.0,
        ..Params::builtin("walk-direct", None).unwrap()
    };
    let walk_t = Params {
        busy_grade: 1.0,
        ..Params::builtin("walk-direct", None).unwrap()
    };
    assert_eq!(lowering(&walk_s, &walk_t, false), Some(1.0), "foot ignores busy_grade");

    // 4. Foot places_vibrant mismatch: worst-case busy swap + general char_rise (no 1.0 shortcut when s_vib != 1.0).
    let mut w_s = Params::builtin("walk-chill", None).unwrap();
    w_s.places_vibrant = false;
    w_s.beside_busy_factor = 0.2;
    w_s.vibrant_busy_factor = 0.8;
    w_s.vibrant_factor = 1.3;
    let mut w_t = w_s.clone();
    w_t.places_vibrant = true;
    w_t.custom = true;
    // Busy swap: 0.8 / 0.2 = 4.0; char_rise (no shortcut since s_vib = 1.3 != 1.0): 1.3 / 1.0 = 1.3 => 5.2.
    let l_swap = lowering(&w_s, &w_t, false).expect("foot places_vibrant mismatch must be bounded");
    assert!((l_swap - 5.2).abs() < 1e-4, "expected 5.2, got {l_swap}");

    // Verify tightness on an `.areas`-only edge with AREA_BUSY | AREA_VIBRANT_EXPLORE (disjoint from AREA_VIBRANT).
    let mut net = Network::new(&[[0, 0], [10_000, 0]]);
    let e = net.edge(0, 1);
    e.way.road_class = RoadClass::Primary as u8;
    e.way.level = BUSY;
    e.area = graph::AREA_BUSY | graph::AREA_VIBRANT_EXPLORE;
    let g = net.build();
    let ms = Metric::lazy(&g, w_s.clone());
    let mt = Metric::lazy(&g, w_t.clone());
    assert!(mt.weight(0) * l_swap >= ms.weight(0) * (1.0 - 1e-5));

    // Inverted busy factors & NaN/negative guards when places_vibrant differs.
    let mut w_bad = w_s.clone();
    w_bad.vibrant_busy_factor = f32::NAN;
    assert_eq!(lowering(&w_bad, &w_t, false), None);
    let mut w_neg_t = w_t.clone();
    w_neg_t.beside_busy_factor = -0.5;
    assert_eq!(lowering(&w_s, &w_neg_t, false), None);
}
