//! Waypoints in an island of the map: an end shut in a piece of the
//! map too big for snapping to skip, but cut off from the other end, moves
//! to the nearest street off it within 500 m; a trip within the piece stays
//! in it; an end further than that from any other street still has no way.
use crate::support::Network;
use crate::*;
use sidewinder_core::graph;

/// A town of 16 by 16 junctions 111 m apart, and east of it, 278 m away,
/// a piece of 12 by 12 (264 stretches, so snapping keeps it) joined to
/// nothing.
fn map() -> &'static App {
    static APP: OnceLock<App> = OnceLock::new();
    APP.get_or_init(|| {
        let mut nodes = Vec::new();
        for (side, x0) in [(16u32, 0i32), (12, 175_000)] {
            for i in 0..side * side {
                nodes.push([x0 + (i % side) as i32 * 10_000, (i / side) as i32 * 10_000]);
            }
        }
        let mut n = Network::new(&nodes);
        for (side, first) in [(16u32, 0u32), (12, 256)] {
            for i in 0..side * side {
                let (x, y) = (i % side, i / side);
                if x + 1 < side {
                    n.edge(first + i, first + i + 1);
                }
                if y + 1 < side {
                    n.edge(first + i, first + i + side);
                }
            }
        }
        App::of(Map::new(Box::leak(Box::new(n.build()))))
    })
}

fn route(mode: &str, points: &[[f64; 2]]) -> Result<Value, Problem> {
    map().route(&crate::street::read(json!({"waypoints": points, "mode": mode})).expect("a route body"))
}

fn line(answer: &Value) -> Vec<[f64; 2]> {
    answer["geometry"]["coordinates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| [c[0].as_f64().unwrap(), c[1].as_f64().unwrap()])
        .collect()
}

const TOWN: [f64; 2] = [0.005, 0.005];
/// On the piece's west side, 278 m from the town's east edge (0.015).
const WEST: [f64; 2] = [0.0175, 0.0065];
const INSIDE: [f64; 2] = [0.0225, 0.0105];
/// On its east side, 1.5 km from the town.
const EAST: [f64; 2] = [0.0285, 0.0065];

#[test]
fn an_end_shut_in_a_piece_of_the_map_moves_to_the_nearest_street_off_it() {
    for mode in ["bike", "walk"] {
        let out = route(mode, &[WEST, TOWN]).unwrap();
        let first = line(&out)[0];
        assert!(first[0] <= 0.015 + 1e-6, "{mode}: starts in the town, at its nearest street: {first:?}");
        assert!(graph::haversine(first, WEST) < 500.0, "{mode}");
        let back = route(mode, &[TOWN, WEST]).unwrap();
        assert!(line(&back).last().unwrap()[0] <= 0.015 + 1e-6, "{mode}: ends in the town");
        // A stop in the piece, between two in the town: both legs meet there.
        let through = route(mode, &[TOWN, WEST, [0.005, 0.012]]).unwrap();
        assert!(line(&through).iter().all(|c| c[0] <= 0.015 + 1e-6), "{mode}: never in the piece");
    }
}

#[test]
fn a_trip_within_the_piece_stays_in_it_and_a_far_end_still_has_no_way() {
    let out = route("bike", &[WEST, INSIDE]).unwrap();
    assert!(line(&out).iter().all(|c| c[0] >= 0.0175 - 1e-6), "within the piece");
    // Further than 500 m from any street off the piece.
    assert_eq!(route("bike", &[EAST, TOWN]).unwrap_err().code, "no_route");
    // A stop the leg before ended at stays put: from there, no way out.
    assert_eq!(route("bike", &[WEST, INSIDE, TOWN]).unwrap_err().code, "no_route");
}

#[test]
fn parallel_multi_stop_island_relocation_cascade_matches_sequential() {
    let g = map().maps[0].g;
    let seq_app = App::of(Map::new(g)).with_workers(1);
    let par_app = App::of(Map::new(g)).with_workers(8);

    let strip_ms = |mut v: Value| {
        if let Some(meta) = v.get_mut("meta").and_then(Value::as_object_mut) {
            meta.remove("ms");
        }
        v
    };

    const TOWN2: [f64; 2] = [0.005, 0.012];
    const TOWN3: [f64; 2] = [0.009, 0.002];
    /// Second point on the island's west side (also within 500 m of town's east edge).
    const WEST2: [f64; 2] = [0.0175, 0.0095];

    let cases: &[(&str, &str, &[[f64; 2]])] = &[
        // Leg 0 relocates its destination `WEST` into town; leg 1 must start from the relocated snap.
        ("bike_2leg_island_mid", "bike", &[TOWN, WEST, TOWN2]),
        ("walk_2leg_island_mid", "walk", &[TOWN, WEST, TOWN2]),
        // 3 legs: during parallel pass, leg 1 fails on stale `WEST` and aborts leg 2;
        // post-join must re-run leg 1 from the relocated snap AND recover leg 2 cleanly.
        ("bike_3leg_abort_recovery", "bike", &[TOWN, WEST, TOWN2, TOWN3]),
        // Cascading relocation across two consecutive island waypoints.
        ("bike_3leg_cascade", "bike", &[TOWN, WEST, WEST2, TOWN2]),
        ("walk_3leg_cascade", "walk", &[TOWN, WEST, WEST2, TOWN2]),
    ];

    for &(label, mode, pts) in cases {
        let body: RouteBody = crate::street::read(json!({"waypoints": pts, "mode": mode})).unwrap();
        let seq = strip_ms(seq_app.route(&body).unwrap());
        // Run multiple times on the 8-worker app to exercise different thread schedules.
        for run in 0..5 {
            let par = strip_ms(par_app.route(&body).unwrap());
            assert_eq!(par, seq, "{label} run {run}: parallel output diverged from sequential");
            assert!(
                line(&par).iter().all(|c| c[0] <= 0.015 + 1e-6),
                "{label} run {run}: route entered disconnected island"
            );
            assert_eq!(par_app.admission.search.available_permits(), 8, "{label}: leaked permit");
        }
    }

    // Error case: leg 0 succeeds inside the island, leg 1 cannot leave it.
    let err_body: RouteBody = crate::street::read(json!({"waypoints": [WEST, INSIDE, TOWN], "mode": "bike"})).unwrap();
    let seq_err = seq_app.route(&err_body).unwrap_err();
    let par_err = par_app.route(&err_body).unwrap_err();
    assert_eq!((par_err.status, par_err.code, par_err.message), (seq_err.status, seq_err.code, seq_err.message));
    assert_eq!(par_app.admission.search.available_permits(), 8);
}
