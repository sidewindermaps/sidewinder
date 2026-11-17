//! The hierarchy as the server serves it (#87, milestone 3): a map with its
//! `.hier` and weights searches each model they bound under their potential
//! and answers the same city routes as without; a map without them serves
//! on landmarks as before; internal health says which estimate each map uses.
use super::*;
use crate::support::{Network, at};
use sidewinder_core::graph;
use sidewinder_core::search::{SearchControl, Snap};

pub(crate) use crate::town::{town, write_pool};

#[test]
fn a_map_with_its_hierarchy_answers_the_same_routes_and_says_so() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-server-hierarchy-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct"]);
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    let with = App::of(Map::new(g).with_hierarchy(Some(pool)));
    let without = App::of(Map::new(g));
    // Which models search under it: the pool's own, and a rider's settings
    // on them (divided by λ); not walks of other rules, nor Alleycat.
    // (λ: 1 for its own profile, over 1 for another's divided, None for none.)
    for (mode, profile, preferences, modifiers, own) in [
        ("bike", "safer", json!({}), json!({}), Some(true)),
        ("bike", "direct", json!({}), json!({}), Some(true)),
        ("bike", "explore", json!({}), json!({}), Some(true)),
        ("bike", "safer", json!({"hills": 0.2}), json!({"cargo": true}), Some(false)),
        ("bike", "scofflaw", json!({}), json!({}), None),
        ("walk", "direct", json!({}), json!({}), Some(true)),
        ("walk", "chill", json!({}), json!({}), None),
    ] {
        let p = crate::street::model(mode, profile, preferences, modifiers);
        let m = with.maps[0].metric(&p);
        let lambda = m.potential.as_ref().map(|e| e.divide);
        assert_eq!(lambda.map(|l| l == 1.0), own, "{mode} {profile}: λ {lambda:?}");
        assert!(m.alt.is_none() && m.tiles.is_none());
        assert!(without.maps[0].metric(&p).potential.is_none());
    }
    // The same routes, every profile and a rider's settings, short and across
    // the town, with a stop.
    let trips = [
        vec![at(g, 3, 0.4).point, at(g, 200, 0.6).point],
        vec![at(g, 250, 0.1).point, at(g, 40, 0.9).point],
        vec![at(g, 120, 0.5).point, at(g, 10, 0.5).point, at(g, 300, 0.3).point],
        vec![at(g, 77, 0.2).point, at(g, 80, 0.8).point],
    ];
    let mut compared = 0;
    for (mode, profiles) in [
        ("bike", &["safer", "direct", "explore", "scofflaw"][..]),
        ("walk", &["chill", "direct", "explore"][..]),
    ] {
        for profile in profiles {
            let settings = if mode == "bike" { json!({"cargo": true}) } else { json!({"stepFree": true}) };
            let hills = if mode == "bike" { 0.2 } else { 0.45 };
            for (preferences, modifiers) in [(json!({}), json!({})), (json!({"hills": hills}), settings)] {
                for points in &trips {
                    let body: RouteBody =
                        crate::street::read(json!({"mode": mode, "profile": profile, "preferences": preferences, "modifiers": modifiers, "waypoints": points}))
                            .unwrap();
                    let (a, b) = (with.route(&body).unwrap(), without.route(&body).unwrap());
                    for field in ["geometry", "distance", "duration", "ascent"] {
                        assert_eq!(a[field], b[field], "{mode} {profile} {modifiers}: {field}");
                    }
                    compared += 1;
                }
            }
        }
    }
    assert_eq!(compared, 7 * 2 * trips.len());
    // Internal health says which estimate each map uses, model by model;
    // public health doesn't.
    let estimate = |app: &App| -> Value {
        let body: Value = serde_json::from_slice(&app.health_cache().body(false)).unwrap();
        body["maps"][0]["estimate"].clone()
    };
    let said = estimate(&with);
    let said: Vec<&str> = said.as_str().unwrap().split(", ").collect();
    assert_eq!(
        said,
        [
            "calm hierarchy own",
            "direct hierarchy own",
            "wander hierarchy own",
            "alleycat straight line",
            "walk-direct hierarchy own",
            "walk-chill straight line",
            "walk-explore straight line"
        ]
    );
    assert_eq!(
        estimate(&without),
        json!(
            "calm straight line, direct straight line, wander straight line, alleycat straight line, walk-direct straight line, walk-chill straight line, walk-explore straight line"
        )
    );
    let public: Value = serde_json::from_slice(&with.health_cache().public_body(false, false)).unwrap();
    assert!(public["maps"][0].get("estimate").is_none(), "{public}");
    // A pool without any profile is no hierarchy.
    let empty = write_pool(g, &dir.join("empty"), &[]);
    assert!(empty.profiles.is_empty());
    assert!(Map::new(g).with_hierarchy(Some(empty)).hierarchy().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A map with its hierarchy and no landmarks (#87, 7b: a region's
/// `landmarks` off), with the pool the regions outside North America carry:
/// every model and endpoint answers. The pool's models search under their
/// own weights, and Alleycat and Chill and Explore walks, which no profile
/// here bounds, on the straight line, a long leg with 16 M to settle.
#[tokio::test]
async fn a_map_with_its_hierarchy_and_no_landmarks_serves_every_model() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-no-alt-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct"]);
    assert!(!dir.join("town.byway.alt").exists());
    let app = Arc::new(App::of(Map::new(g).with_hierarchy(Some(pool))));
    let map = &app.maps[0];
    let (a, b) = (at(g, 3, 0.4), at(g, 200, 0.6));
    // (mode, profile, its divisor: 1 its own, over 1 another's, None the straight line)
    for (mode, profile, own) in [
        ("bike", "safer", Some(true)),
        ("bike", "direct", Some(true)),
        ("bike", "explore", Some(true)),
        ("bike", "scofflaw", None),
        ("walk", "direct", Some(true)),
        ("walk", "chill", None),
        ("walk", "explore", None),
    ] {
        let p = app.builtin(mode, profile);
        let m = map.metric(&p);
        assert_eq!(m.potential.as_ref().map(|e| e.divide == 1.0), own, "{mode} {profile}");
        assert!(m.alt.is_none() && m.tiles.is_none());
        // A long leg with no close estimate (none, or divided by more than
        // 3) may settle 16 M here; one on its own weights keeps the usual
        // budget. A short one keeps it either way.
        let far = Snap {
            point: [a.point[0] + 0.5, a.point[1]],
            ..b
        };
        for (to, long) in [(&b, false), (&far, true)] {
            let mut control = SearchControl::default();
            let usual = control.max_settled;
            map.loose_leg_budget(&mut control, &m, &a, to);
            let more = long && m.potential.as_ref().is_none_or(|e| e.divide > profiles::POTENTIAL_LAMBDA_MAX);
            assert_eq!(more, long && own != Some(true), "{mode} {profile}");
            assert_eq!(
                control.max_settled,
                if more { profiles::PREPARING_SETTLED.max(usual) } else { usual },
                "{mode} {profile} {long}"
            );
        }
        for (endpoint, fields) in [
            ("route", json!({"waypoints": [a.point, b.point]})),
            ("matrix", json!({"from": a.point, "to": [b.point]})),
            ("detours", json!({"from": a.point, "to": b.point, "stops": [b.point]})),
            ("isochrone", json!({"from": a.point, "bands": [60.0]})),
            ("sketch", json!({"line": [a.point, b.point]})),
            ("loop", json!({"from": a.point, "distance": 2000.0, "seed": 1})),
            ("annotate", json!({"line": [a.point, b.point]})),
        ] {
            // Scofflaw loops and sketches aren't offered.
            if profile == "scofflaw" && ["loop", "sketch"].contains(&endpoint) {
                continue;
            }
            let mut body = fields;
            body["mode"] = json!(mode);
            body["profile"] = json!(profile);
            let req = Request::post(format!("/v1/{endpoint}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = router(app.clone()).oneshot(req).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{mode} {profile} {endpoint}: {}", String::from_utf8_lossy(&bytes));
        }
    }
    // A rider's settings on a pool profile: cargo divides Safer's by 4.18,
    // past what counts as close; hills avoided by 2.43, within it.
    let far = Snap {
        point: [a.point[0] + 0.5, a.point[1]],
        ..b
    };
    for (preferences, modifiers, more) in [(json!({}), json!({"cargo": true}), true), (json!({"hills": 0.2}), json!({}), false)] {
        let m = map.metric(&crate::street::model("bike", "safer", preferences, modifiers));
        let e = m.potential.as_ref().expect("Safer's potential, divided");
        assert_eq!(e.divide > profiles::POTENTIAL_LAMBDA_MAX, more, "λ {}", e.divide);
        let mut control = SearchControl::default();
        let usual = control.max_settled;
        map.loose_leg_budget(&mut control, &m, &a, &far);
        assert_eq!(control.max_settled, if more { profiles::PREPARING_SETTLED.max(usual) } else { usual });
    }
    // v2, each start and a custom profile from one; v2's estimate says what
    // each gets.
    for (mode, profile, preferences, said) in [
        ("bike", "safer", json!({}), "own"),
        ("bike", "scofflaw", json!({}), "none"),
        ("bike", "explore", json!({"parks": 1.5}), "shared"),
        ("walk", "chill", json!({}), "none"),
        ("walk", "explore", json!({}), "none"),
        ("bike", "blank", json!({}), "none"),
        ("walk", "blank", json!({}), "shared"),
    ] {
        for endpoint in ["route", "detours", "matrix", "loop", "sketch"] {
            if profile == "scofflaw" && ["loop", "sketch"].contains(&endpoint) {
                continue;
            }
            let mut body = match endpoint {
                "route" => json!({"waypoints": [a.point, b.point]}),
                "detours" => json!({"from": a.point, "to": b.point, "stops": [b.point]}),
                "matrix" => json!({"from": a.point, "to": [b.point]}),
                "loop" => json!({"from": a.point, "distance": 2000.0, "seed": 1}),
                _ => json!({"line": [a.point, b.point]}),
            };
            body["mode"] = json!(mode);
            body["profile"] = json!(profile);
            if preferences != json!({}) {
                body["preferences"] = preferences.clone();
            }
            let req = Request::post(format!("/v1/{endpoint}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = router(app.clone()).oneshot(req).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{mode} {profile} {endpoint}: {}", String::from_utf8_lossy(&bytes));
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(answer["profile"]["estimate"], json!(said), "{mode} {profile} {endpoint}: {answer}");
        }
    }
    let health: Value = serde_json::from_slice(&app.health_cache().body(false)).unwrap();
    let said = health["maps"][0]["estimate"].as_str().unwrap().to_string();
    assert!(!said.contains("tiles") && !said.contains("landmarks"), "{said}");
    assert!(said.contains("alleycat straight line") && said.contains("walk-explore straight line"), "{said}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The limit that keeps today's riders' answers: on a map with its
/// landmarks (and its hierarchy) a long leg with no close estimate keeps its
/// limit; only a map without them raises it to 16 M (#87, 7b). Searched for
/// real, through the server's own leg searches, with a limit of a few states
/// that a town-wide leg can't finish in, and a long leg made 100 m long.
#[test]
fn only_a_map_without_landmarks_lifts_a_long_legs_limit() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-loose-budget-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("town.byway.alt");
    let mut built = sidewinder_core::landmarks::Builder::new(&file, 1).unwrap();
    built.add(g, &Metric::cached(g, Params::builtin("safer", None).unwrap()), 4).unwrap();
    built.finish().unwrap();
    let sets = sidewinder_core::landmarks::load(&file, g).unwrap();
    let pool = write_pool(g, &dir.join("pool"), &["safer", "direct", "explore", "walk-direct"]);
    let bare = App::of(Map::new(g).with_hierarchy(Some(pool.clone())));
    let both = App::of(Map::new(g).with_landmarks(sets).with_hierarchy(Some(pool)));
    let (a, b) = (at(g, 3, 0.4), at(g, 200, 0.6));
    let tight = SearchControl {
        max_settled: 5,
        ..SearchControl::default()
    };
    // Alleycat (no estimate) and Safer with cargo (Safer's ÷ 4.18).
    for (profile, modifiers) in [("scofflaw", json!({})), ("safer", json!({"cargo": true}))] {
        for (_app, lifted) in [(&bare, true), (&both, false)] {
            let mut p = crate::street::model("bike", profile, json!({}), modifiers.clone());
            p.long_leg_m = 100.0;
            let map = &_app.maps[0];
            let m = map.metric(&p);
            assert!(m.potential.as_ref().is_none_or(|e| e.divide > profiles::POTENTIAL_LAMBDA_MAX), "{profile}");
            let plain = map.search(&m, &a, &b, &tight);
            let capped = map.search_capped_controlled(&m, &a, &b, &tight);
            assert_eq!(plain.is_ok(), lifted, "{profile} lifted {lifted}");
            assert_eq!(capped.is_ok(), lifted, "{profile} lifted {lifted}");
            if let Err(e) = plain {
                assert_eq!(e.code, "search_exhausted");
            }
        }
        // A leg under the long-leg length keeps the limit, landmarks or not.
        let p = bare.builtin("bike", profile);
        let m = bare.maps[0].metric(&p);
        assert!(bare.maps[0].search(&m, &a, &b, &tight).is_err(), "{profile}, short");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A drive's leg over 100 km in a straight line (#87 7f, #91): searched where
/// the map's hierarchy carries the car's weights; refused before snapping,
/// 400 `too_far`, without a hierarchy or where its pool has no car.
#[test]
fn a_long_drive_answers_where_the_hierarchy_serves_the_car() {
    // A road of 200 stretches of about a kilometre each, open to cars.
    let nodes: Vec<[i32; 2]> = (0..=200).map(|k| [k * 90_000, 0]).collect();
    let mut n = Network::new(&nodes);
    for k in 0..200 {
        n.edge(k, k + 1);
    }
    let mut g = n.build();
    g.car_ways = vec![
        sidewinder_core::car::CarWay {
            fwd: 80,
            bwd: 80,
            flags: 0,
            _pad: 0,
        };
        g.ways.len()
    ]
    .leak();
    let g: &'static Graph = Box::leak(Box::new(g));
    let dir = std::env::temp_dir().join(format!("sidewinder-server-car-cap-{}", std::process::id()));
    let (start, near, far) = (at(g, 0, 0.0).point, at(g, 90, 0.0).point, at(g, 199, 1.0).point);
    assert!(graph::haversine(start, near) < sidewinder_core::car::LEG_MAX_M);
    assert!(graph::haversine(start, far) > 1.9 * sidewinder_core::car::LEG_MAX_M);
    let drive = |points: &[[f64; 2]]| -> RouteBody { crate::street::read(json!({"mode": "car", "waypoints": points})).unwrap() };
    let car = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.join("car"), &["car"]))));
    let bike = App::of(Map::new(g).with_hierarchy(Some(write_pool(g, &dir.join("bike"), &["direct"]))));
    let bare = App::of(Map::new(g));
    let p = Params::builtin("car", None).unwrap();
    assert!(car.maps[0].drives_far(&p));
    assert!(!bike.maps[0].drives_far(&p) && !bare.maps[0].drives_far(&p));
    // Long, and with a short leg before it; every style.
    for points in [vec![start, far], vec![near, start, far]] {
        let answer = car.route(&drive(&points)).unwrap();
        assert!(answer["distance"].as_f64().unwrap() > 190_000.0, "{answer}");
        for profile in ["no-highways", "fewer-turns"] {
            let body: RouteBody = crate::street::read(json!({"mode": "car", "profile": profile, "waypoints": points})).unwrap();
            assert!(car.route(&body).is_ok(), "{profile}");
        }
        for app in [&bike, &bare] {
            let e = app.route(&drive(&points)).unwrap_err();
            assert_eq!((e.status, e.code, e.message.as_str()), (400, "too_far", sidewinder_core::car::TOO_FAR));
        }
    }
    // Under the cap: the same answer on every map.
    let short = car.route(&drive(&[start, near])).unwrap();
    for app in [&bike, &bare] {
        let other = app.route(&drive(&[start, near])).unwrap();
        for field in ["geometry", "distance", "duration", "steps"] {
            assert_eq!(short[field], other[field], "{field}");
        }
    }
    // A far leg off the map stays too far, as before the cap could lift.
    let e = car.route(&drive(&[start, [50.0, 50.0]])).unwrap_err();
    assert_eq!((e.status, e.code), (400, "too_far"));
    std::fs::remove_dir_all(dir).unwrap();
}
