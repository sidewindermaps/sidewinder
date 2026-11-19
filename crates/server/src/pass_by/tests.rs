//! Pass-by points on `/v1/route` (#135, design notes), on the
//! hierarchy tests' town: passed without a stop, dropped when nothing
//! passes or it costs too much, in order, with ids, on foot, under the
//! hierarchy, and every request that can't be one refused.
use crate::hierarchy_tests::{town, write_pool};
use crate::support::at;
use crate::*;
use sidewinder_core::graph;
use sidewinder_core::hierarchy::Pool;
use sidewinder_core::search::{Search, SearchControl};

fn app() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| App::of(Map::new(town())))
}

fn route(app: &App, body: Value) -> Result<Value, Problem> {
    app.route(&crate::street::read(body).expect("a route body"))
}

/// The trips: across the town, and a shorter one.
fn trips() -> [([f64; 2], [f64; 2]); 3] {
    let g = town();
    [
        (at(g, 3, 0.4).point, at(g, 200, 0.6).point),
        (at(g, 250, 0.1).point, at(g, 40, 0.9).point),
        (at(g, 120, 0.5).point, at(g, 300, 0.3).point),
    ]
}

/// Midway along a stretch beside the route from `a` to `b` (sharing a
/// junction with it, off it): a point the route has to leave its way to
/// pass within 15 m.
fn beside(app: &App, mode: &str, profile: &str, a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    let g = town();
    let map = &app.maps[0];
    let m = map.metric(&app.builtin(mode, profile));
    let (sa, sb) = (map.snap_point(&m, a).unwrap(), map.snap_point(&m, b).unwrap());
    let (r, _) = map.search_capped_controlled(&m, &sa, &sb, &SearchControl::request()).unwrap();
    let on: std::collections::HashSet<u32> = r.pieces.iter().map(|p| p.de >> 1).collect();
    // From the route's middle junction outwards.
    let n = r.pieces.len();
    let e = (0..n)
        .map(|k| if k % 2 == 0 { n / 2 + k / 2 } else { (n / 2).wrapping_sub(k / 2 + 1) })
        .filter(|&i| i < n - 1)
        .flat_map(|i| g.out_arcs(g.head(r.pieces[i].de)).iter().map(|&de| de >> 1))
        .find(|e| !on.contains(e) && (m.usable(e * 2) || m.usable(e * 2 + 1)))
        .expect("a stretch beside the route");
    at(g, e, 0.5).point
}

fn steps_say_no_stop_or_turn_back(answer: &Value) {
    for s in answer["steps"].as_array().unwrap() {
        assert!(!s["text"].as_str().unwrap().contains("Waypoint"), "{s}");
        assert!(!["uTurn", "uTurnLeft", "uTurnRight"].contains(&s["maneuver"].as_str().unwrap()), "{s}");
    }
}

/// `passes[i]` is passed: within its distance, along the route, at a coordinate.
fn passed(answer: &Value, i: usize, within: f64) -> (f64, f64) {
    let p = &answer["passes"][i];
    assert_eq!(p["passed"], json!(true), "{p}");
    assert!(p.get("reason").is_none(), "{p}");
    let (at, off, index) = (p["at"].as_f64().unwrap(), p["off"].as_f64().unwrap(), p["index"].as_u64().unwrap());
    assert!(off <= within, "{p}");
    assert!(at <= answer["distance"].as_f64().unwrap() + 1.0, "{p}");
    assert!((index as usize) < answer["geometry"]["coordinates"].as_array().unwrap().len(), "{p}");
    (at, off)
}

#[test]
fn a_point_beside_the_route_is_passed_without_a_stop() {
    let app = app();
    for (a, b) in trips() {
        let q = beside(app, "bike", "safer", a, b);
        let plain = route(app, json!({"waypoints": [a, b]})).unwrap();
        assert!(plain.get("passes").is_none(), "no passes without pass-by points");
        let pass = route(app, json!({"waypoints": [a, {"point": q, "pass": true, "within": 15}, b]})).unwrap();
        let (at, off) = passed(&pass, 0, 15.0);
        assert_eq!(pass["passes"][0]["waypoint"], json!(1));
        assert!(pass["passes"][0].get("id").is_none() && pass["passes"][0].get("extraDuration").is_none());
        assert_ne!(
            pass["geometry"]["coordinates"], plain["geometry"]["coordinates"],
            "the route leaves its way to pass it"
        );
        steps_say_no_stop_or_turn_back(&pass);
        // `off` is the line's distance there, and `at` its place along it.
        let coords = pass["geometry"]["coordinates"].as_array().unwrap();
        let near = coords
            .iter()
            .map(|c| graph::haversine([c[0].as_f64().unwrap(), c[1].as_f64().unwrap()], q))
            .fold(f64::INFINITY, f64::min);
        assert!(near + 2.0 >= off, "a coordinate {near} m off, the line {off}");
        assert!(at > 0.0);
        // The same point as a stop: a step for it.
        let timeless = |mut v: Value| {
            v["meta"]["ms"] = json!(0);
            v
        };
        let stop = timeless(route(app, json!({"waypoints": [a, q, b]})).unwrap());
        assert!(stop["steps"].as_array().unwrap().iter().any(|s| s["text"] == "Waypoint 1"));
        // A pass-by object with pass false is a stop, as the array is.
        let object = route(app, json!({"waypoints": [a, {"point": q}, b]})).unwrap();
        assert_eq!(timeless(object), stop);
        let object = route(app, json!({"waypoints": [{"point": a, "pass": false}, {"point": q, "pass": false}, b]})).unwrap();
        assert_eq!(timeless(object), stop);
    }
}

/// From a junction, the route's first stretch is the snap's own, of no
/// length: a point on the street the trip sets off along is still passed,
/// and located on the route.
#[test]
fn a_point_on_the_first_street_from_a_junction_is_passed() {
    let app = app();
    let g = town();
    let map = &app.maps[0];
    let m = map.metric(&app.builtin("bike", "safer"));
    let b = trips()[0].1;
    let sb = map.snap_point(&m, b).unwrap();
    let mut tried = 0;
    for v in (0..g.n_nodes() as u32).filter(|&v| g.out_arcs(v).len() >= 3).step_by(7).take(40) {
        let a = g.coord(v);
        let sa = map.snap_point(&m, a).unwrap();
        let (r, _) = map.search_capped_controlled(&m, &sa, &sb, &SearchControl::request()).unwrap();
        // The first street the trip rides along.
        let Some(first) = r.pieces.iter().find(|p| p.len >= 0.01) else { continue };
        if r.pieces.len() < 3 || first.len < 40.0 || sa.frac > 0.0 && sa.frac < 1.0 {
            continue;
        }
        tried += 1;
        let q = at(g, first.de >> 1, 0.5).point;
        let pass = route(app, json!({"waypoints": [a, {"point": q, "pass": true, "within": 15}, b]})).unwrap();
        let (_, off) = passed(&pass, 0, 15.0);
        assert!(off <= 1.0, "{off}");
    }
    assert!(tried >= 5, "{tried} trips from a junction");
}

#[test]
fn a_point_on_the_route_changes_nothing() {
    let app = app();
    let g = town();
    let (a, b) = trips()[0];
    let plain = route(app, json!({"waypoints": [a, b]})).unwrap();
    let map = &app.maps[0];
    let m = map.metric(&app.builtin("bike", "safer"));
    let (sa, sb) = (map.snap_point(&m, a).unwrap(), map.snap_point(&m, b).unwrap());
    let (r, _) = map.search_capped_controlled(&m, &sa, &sb, &SearchControl::request()).unwrap();
    let q = at(g, r.pieces[r.pieces.len() / 2].de >> 1, 0.5).point;
    let pass = route(app, json!({"waypoints": [a, {"point": q, "pass": true, "maxExtraDuration": 0}, b]})).unwrap();
    for field in ["geometry", "distance", "duration", "steps", "classes", "crossings"] {
        assert_eq!(pass[field], plain[field], "{field}");
    }
    let (_, off) = passed(&pass, 0, 40.0);
    assert!(off <= 1.0, "{off}");
    assert_eq!(pass["passes"][0]["extraDuration"], json!(0));
}

#[test]
fn a_point_nothing_passes_is_dropped_and_the_trip_goes_on() {
    let app = app();
    let (a, b) = trips()[1];
    let plain = route(app, json!({"waypoints": [a, b]})).unwrap();
    // Off the town altogether, and in it but 50 m from any street at 10 m.
    let far = [a[0] + 0.05, a[1] + 0.05];
    for (q, within) in [(far, 200.0), (far, 40.0)] {
        for max in [None, Some(600.0)] {
            let mut w = json!({"point": q, "pass": true, "within": within});
            if let Some(max) = max {
                w["maxExtraDuration"] = json!(max);
            }
            let pass = route(app, json!({"waypoints": [a, w, b]})).unwrap();
            assert_eq!(pass["geometry"]["coordinates"], plain["geometry"]["coordinates"]);
            assert_eq!(pass["passes"], json!([{"waypoint": 1, "passed": false, "reason": "unreachable"}]));
        }
    }
}

#[test]
fn a_point_over_its_budget_is_dropped_with_what_it_would_add() {
    let app = app();
    for (a, b) in trips() {
        let q = beside(app, "bike", "safer", a, b);
        let plain = route(app, json!({"waypoints": [a, b]})).unwrap();
        let free = route(app, json!({"waypoints": [a, {"point": q, "pass": true, "within": 15, "id": "x"}, b]})).unwrap();
        let extra = (free["duration"].as_f64().unwrap() - plain["duration"].as_f64().unwrap()).max(0.0).round();
        let over = route(
            app,
            json!({"waypoints": [a, {"point": q, "pass": true, "within": 15, "maxExtraDuration": 0, "id": "x"}, b]}),
        )
        .unwrap();
        if extra > 0.0 {
            assert_eq!(over["geometry"]["coordinates"], plain["geometry"]["coordinates"]);
            assert_eq!(
                over["passes"],
                json!([{"waypoint": 1, "id": "x", "passed": false, "reason": "too_costly", "extraDuration": extra as i64}])
            );
        }
        // Within its budget: passed, the same route as without one, with what it adds.
        let within = route(
            app,
            json!({"waypoints": [a, {"point": q, "pass": true, "within": 15, "maxExtraDuration": 3600, "id": "x"}, b]}),
        )
        .unwrap();
        assert_eq!(within["geometry"]["coordinates"], free["geometry"]["coordinates"]);
        assert_eq!(within["passes"][0]["extraDuration"], json!(extra as i64));
        assert_eq!(within["passes"][0]["id"], json!("x"));
        passed(&within, 0, 15.0);
        // The search's work counts every search the leg made: the leg
        // without the point, searched first, and the one past it.
        let work = |v: &Value| v["meta"]["work"].as_u64().unwrap();
        assert!(work(&free) > work(&plain) && work(&within) > work(&plain));
    }
}

#[test]
fn two_points_are_passed_in_the_order_given() {
    let app = app();
    let (a, b) = trips()[0];
    let g = town();
    let (p, q) = (at(g, 150, 0.5).point, at(g, 60, 0.5).point);
    let mut orders = Vec::new();
    for (first, second) in [(p, q), (q, p)] {
        let answer = route(
            app,
            json!({"waypoints": [a, {"point": first, "pass": true, "id": "first"}, {"point": second, "pass": true, "id": "second"}, b]}),
        )
        .unwrap();
        let (at1, _) = passed(&answer, 0, 40.0);
        let (at2, _) = passed(&answer, 1, 40.0);
        assert!(at1 <= at2, "{at1} then {at2}");
        assert_eq!(answer["passes"][0]["id"], json!("first"));
        assert_eq!(answer["passes"][1]["waypoint"], json!(2));
        steps_say_no_stop_or_turn_back(&answer);
        orders.push(answer["distance"].clone());
    }
    // A stop between them: each leg passes its own, and only the stop has a step.
    let answer = route(
        app,
        json!({"waypoints": [a, {"point": p, "pass": true}, at(g, 100, 0.5).point, {"point": q, "pass": true}, b]}),
    )
    .unwrap();
    passed(&answer, 0, 40.0);
    passed(&answer, 1, 40.0);
    assert_eq!(answer["passes"][1]["waypoint"], json!(3));
    let stops: Vec<_> = answer["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["text"].as_str().unwrap().starts_with("Waypoint"))
        .collect();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert_eq!(stops[0]["text"], json!("Waypoint 1"));
}

#[test]
fn walks_pass_points_on_either_side() {
    let app = app();
    for profile in ["chill", "direct", "explore"] {
        for (a, b) in trips() {
            let q = beside(app, "walk", profile, a, b);
            let plain = route(app, json!({"mode": "walk", "profile": profile, "waypoints": [a, b]})).unwrap();
            let pass = route(
                app,
                json!({"mode": "walk", "profile": profile, "waypoints": [a, {"point": q, "pass": true, "within": 15}, b]}),
            )
            .unwrap();
            passed(&pass, 0, 15.0);
            steps_say_no_stop_or_turn_back(&pass);
            assert_ne!(pass["geometry"]["coordinates"], plain["geometry"]["coordinates"], "{profile}");
        }
    }
}

/// Under the hierarchy (#87), a leg past points answers as it does on the
/// straight line: the estimate at every stage is a lower bound.
#[test]
fn the_hierarchy_passes_the_same_points_the_same_way() {
    let g = town();
    let dir = std::env::temp_dir().join(format!("sidewinder-pass-by-hierarchy-{}", std::process::id()));
    let pool = write_pool(g, &dir, &["safer", "direct", "explore", "walk-direct"]);
    let with = App::of(Map::new(g).with_hierarchy(Some(pool)));
    let without = app();
    let mut compared = 0;
    for (mode, profile) in [("bike", "safer"), ("bike", "direct"), ("bike", "explore"), ("walk", "direct")] {
        let m = with.maps[0].metric(&with.builtin(mode, profile));
        assert!(m.potential.is_some(), "{mode} {profile}");
        for (a, b) in trips() {
            let q = beside(without, mode, profile, a, b);
            let r = at(g, 90, 0.3).point;
            let body = json!({"mode": mode, "profile": profile, "waypoints": [a, {"point": q, "pass": true, "within": 15, "maxExtraDuration": 900}, {"point": r, "pass": true}, b]});
            let (x, y) = (route(&with, body.clone()).unwrap(), route(without, body).unwrap());
            for field in ["geometry", "distance", "duration", "passes"] {
                assert_eq!(x[field], y[field], "{mode} {profile}: {field}");
            }
            compared += 1;
        }
    }
    assert_eq!(compared, 12);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn every_request_that_cant_pass_points_is_refused() {
    let app = app();
    let (a, b) = trips()[0];
    let q = [a[0] + 0.0005, a[1]];
    let pass = |extra: Value| {
        let mut w = json!({"point": q, "pass": true});
        w.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        w
    };
    let bad = |body: Value, says: &str| {
        let e = route(app, body.clone()).expect_err(&body.to_string());
        assert_eq!((e.status, e.code), (400, "bad_request"), "{body}");
        assert!(e.message.contains(says), "{body}: {}", e.message);
    };
    bad(json!({"waypoints": [pass(json!({})), b]}), "first and last");
    bad(json!({"waypoints": [a, pass(json!({}))]}), "first and last");
    bad(
        json!({"waypoints": [a, pass(json!({"within": 9.9})), b]}),
        "within is a number of metres from 10 to 200",
    );
    bad(json!({"waypoints": [a, pass(json!({"within": 200.5})), b]}), "within is");
    bad(
        json!({"waypoints": [a, pass(json!({"maxExtraDuration": -1})), b]}),
        "maxExtraDuration is a number of seconds from 0 to 3600",
    );
    bad(json!({"waypoints": [a, pass(json!({"maxExtraDuration": 3601})), b]}), "maxExtraDuration is");
    bad(json!({"waypoints": [a, pass(json!({"id": "x".repeat(65)})), b]}), "at most 64 characters");
    bad(json!({"waypoints": [a, {"point": q, "within": 40}, b]}), "for pass-by points");
    bad(json!({"waypoints": [a, {"point": q, "pass": false, "id": "x"}, b]}), "for pass-by points");
    bad(json!({"waypoints": [a, {"point": [q[0], 95.0], "pass": true}, b]}), "off the map");
    let eleven: Vec<Value> = std::iter::once(json!(a)).chain((0..11).map(|_| pass(json!({})))).chain([json!(b)]).collect();
    bad(json!({"waypoints": eleven}), "up to 10 points");
    let thirty_one: Vec<Value> = std::iter::once(json!(a)).chain((0..29).map(|_| json!(q))).chain([json!(b)]).collect();
    bad(json!({"waypoints": thirty_one}), "up to 30 points");
    // Ten pass, as do 64 characters, and within's and maxExtra's ends.
    let ten: Vec<Value> = std::iter::once(json!(a)).chain((0..10).map(|_| pass(json!({})))).chain([json!(b)]).collect();
    assert!(route(app, json!({"waypoints": ten})).is_ok());
    for ok in [
        json!({"within": 10, "maxExtraDuration": 0}),
        json!({"within": 200, "maxExtraDuration": 3600, "id": "é".repeat(64)}),
    ] {
        assert!(route(app, json!({"waypoints": [a, pass(ok.clone()), b]})).is_ok(), "{ok}");
    }
    // Unknown fields, and wrong types, aren't read at all.
    for w in [
        json!({"point": q, "pass": true, "radius": 40}),
        json!({"point": q, "pass": "yes"}),
        json!({"point": q, "pass": true, "id": 17}),
        json!({"pass": true}),
    ] {
        assert!(serde_json::from_value::<RouteBody>(json!({"waypoints": [a, w, b]})).is_err(), "{w}");
    }
    // A drive past points isn't offered.
    let e = route(app, json!({"mode": "car", "waypoints": [a, pass(json!({})), b]})).unwrap_err();
    assert_eq!((e.status, e.message.as_str()), (400, "Pass-by points are for trips by bike and on foot."));
}

/// Whether a route rides any stretch both ways.
fn rides_both_ways(des: &[u32]) -> bool {
    let mut seen = std::collections::HashSet::new();
    des.iter().any(|&de| {
        let back = seen.contains(&(de ^ 1));
        seen.insert(de);
        back
    })
}

/// No route rides back along its way to pass a point: past every fifth
/// stretch of the town in turn, on each trip, by bike and on foot, the leg
/// the server answers never rides a stretch both ways (a U-turn is never
/// searched; a way out round a block and back is searched again with the
/// way back closed, or the point dropped), where the search alone does.
#[test]
fn no_point_is_passed_by_riding_out_and_back() {
    use sidewinder_core::pass::{Pass, Passes};
    let app = app();
    let g = town();
    let map = &app.maps[0];
    let mut search = Search::new(g);
    let (mut passed, mut dropped, mut rode_back) = (0, 0, 0);
    for (mode, profile) in [("bike", "safer"), ("bike", "explore"), ("walk", "direct")] {
        let m = map.metric(&app.builtin(mode, profile));
        for (a, b) in trips() {
            let (sa, sb) = (map.snap_point(&m, a).unwrap(), map.snap_point(&m, b).unwrap());
            for e in (0..g.n_edges() as u32).step_by(5) {
                let p = pass_by::PassBy {
                    waypoint: 1,
                    leg: 0,
                    point: at(g, e, 0.5).point,
                    within: 15.0,
                    max_extra: None,
                    id: None,
                    place: None,
                    outline: None,
                };
                let (r, _, out) = map.search_passing(&m, &sa, &sb, &SearchControl::request(), &[&p], pass_by::PASS_WORK).unwrap();
                let des: Vec<u32> = r.pieces.iter().map(|p| p.de).collect();
                if out[0].piece.is_some() {
                    passed += 1;
                    assert!(!rides_both_ways(&des), "{mode} {profile}, past stretch {e}: {des:?}");
                } else {
                    dropped += 1;
                }
                // What the search alone finds.
                let passes = Passes::new(vec![Pass::near(&map.snapper, g, &m, p.point, 15.0)]);
                if let Some(f) = search.route_passing(g, &m, &sa, &sb, &passes) {
                    rode_back += usize::from(rides_both_ways(&f.des));
                }
            }
        }
    }
    assert!(passed > 500, "{passed} passed, {dropped} dropped");
    assert!(rode_back > 0, "no search here rode out and back: the test proves nothing");
}

/// Points near each end of a trip, alternating, from the start's: a route
/// past them in order rides the trip over and over.
fn back_and_forth(a: [f64; 2], b: [f64; 2], k: usize) -> Vec<Value> {
    (0..k)
        .map(|i| {
            let end = if i % 2 == 0 { a } else { b };
            json!({"point": [end[0] + 0.0004 * (i as f64 + 1.0), end[1] + 0.0003], "pass": true, "within": 200})
        })
        .collect()
}

fn route_with(app: &App, body: Value, control: &SearchControl) -> Result<Value, Problem> {
    app.route_controlled(&crate::street::read(body).expect("a route body"), control)
}

/// Dropped, not failed (the review of 2026-11-12): a leg past points
/// answers wherever it answers without them. With the leg's allowance just
/// what the trip without points takes, the searches past points (on their
/// own allowance) leave the leg its whole; and with none for the points,
/// every one is dropped as `too_costly`, without `extraTime`, and the leg
/// is the one without them.
#[test]
fn a_leg_answers_past_points_wherever_it_answers_without_them() {
    let app = app();
    for (a, b) in trips() {
        let plain_body = json!({"waypoints": [a, b]});
        let request = SearchControl::request();
        let plain = route_with(app, plain_body.clone(), &request).unwrap();
        let just = || SearchControl {
            work: Arc::new(sidewinder_core::search::WorkBudget::new(request.work.used())),
            ..SearchControl::default()
        };
        assert_eq!(
            route_with(app, plain_body, &just()).unwrap()["geometry"]["coordinates"],
            plain["geometry"]["coordinates"],
            "exactly enough"
        );
        let mut waypoints = vec![json!(a)];
        waypoints.extend(back_and_forth(a, b, 4));
        waypoints.push(json!(b));
        let answer = route_with(app, json!({"waypoints": waypoints}), &just()).expect("a leg with points answers where it does without");
        assert_eq!(answer["passes"].as_array().unwrap().len(), 4);
        // More than the leg's whole allowance in all: on one allowance, as
        // before, the leg without its points would have had none left.
        assert!(answer["meta"]["work"].as_u64().unwrap() as usize > request.work.used());
        // No allowance at all for the points.
        let map = &app.maps[0];
        let m = map.metric(&app.builtin("bike", "safer"));
        let (sa, sb) = (map.snap_point(&m, a).unwrap(), map.snap_point(&m, b).unwrap());
        let ways: Vec<pass_by::PassBy> = back_and_forth(a, b, 4)
            .iter()
            .enumerate()
            .map(|(i, w)| pass_by::PassBy {
                waypoint: i + 1,
                leg: 0,
                point: [w["point"][0].as_f64().unwrap(), w["point"][1].as_f64().unwrap()],
                within: 200.0,
                max_extra: if i == 0 { Some(600.0) } else { None },
                id: None,
                place: None,
                outline: None,
            })
            .collect();
        let refs: Vec<&pass_by::PassBy> = ways.iter().collect();
        let none = pass_by::Work { total: 0, floor: 0 };
        let (r, _, out) = map.search_passing(&m, &sa, &sb, &just(), &refs, none).unwrap();
        let (p, _) = map.search_capped_controlled(&m, &sa, &sb, &SearchControl::request()).unwrap();
        assert_eq!(r.coords, p.coords);
        for o in &out {
            assert!(o.piece.is_none() && o.reason == Some("too_costly") && o.extra.is_none());
        }
    }
}

/// The review's case on Missouri (2026-11-12), where the graph is: Safer
/// from Columbia to St. Louis answers in 0.2 s, and past four points near
/// alternate ends it answered 422 `too_far` after 20 s, its searches past
/// them having spent the leg's 64 M. It answers now, past what fits in the
/// points' own allowance, the rest dropped.
#[test]
fn columbia_to_st_louis_back_and_forth_answers_as_it_does_without() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let path = root.join("data/graphs/missouri.byway");
    if !path.exists() {
        eprintln!("skip: Missouri graph unavailable");
        return;
    }
    let g: &'static Graph = Box::leak(Box::new(graph::load(&path).unwrap()));
    let pool = Pool::load(&sidewinder_core::hierarchy::path_for(&path), g).ok().map(Arc::new);
    let app = App::of(Map::new(g).with_lazy_weights().with_hierarchy(pool));
    let (columbia, st_louis) = ([-92.3341, 38.9517], [-90.1994, 38.6270]);
    let plain = route_with(&app, json!({"waypoints": [columbia, st_louis]}), &SearchControl::request()).unwrap();
    let mut waypoints = vec![json!(columbia)];
    waypoints.extend(back_and_forth(columbia, st_louis, 4));
    waypoints.push(json!(st_louis));
    let answer = route_with(&app, json!({"waypoints": waypoints}), &SearchControl::request()).expect("answers as without its points");
    let settled = answer["meta"]["work"].as_u64().unwrap() as usize;
    assert!(settled <= pass_by::PASS_WORK.total, "{settled}");
    assert_eq!(answer["passes"].as_array().unwrap().len(), 4);
    if answer["passes"].as_array().unwrap().iter().all(|p| p["passed"] == json!(false)) {
        assert_eq!(answer["geometry"]["coordinates"], plain["geometry"]["coordinates"]);
    }
}
