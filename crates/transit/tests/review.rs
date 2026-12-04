//! Transit routing regression tests (bike restrictions, transfer chaining, Unicode timestamps).
use serde_json::json;
use sidewinder_transit::{
    bikes, plan,
    raptor::{Journey, Leg, Query, Raptor},
    tt::*,
};

fn tables() -> Tables {
    let mut t = Tables {
        meta: json!({"t0": 1793577600}),
        ..Default::default()
    }; // Sunday 2026-11-01 UTC
    t.stops = vec![StopRec::default(); 4];
    t.stop_change = vec![120; 4];
    t.lines = vec![LineRec {
        mode: bikes::RAIL,
        bikes: bikes::RULES,
        ..Default::default()
    }];
    t.day_sets = vec![[u64::MAX; 2]];
    t.str_offsets = vec![0, 0];
    t.routes = vec![RouteRec {
        n_stops: 3,
        n_trips: 2,
        shape: NONE,
        ..Default::default()
    }];
    t.route_stop = vec![0, 1, 2];
    t.route_flags = vec![BOARD | ALIGHT; 3];
    t.route_maxdep = vec![0, 600, 1200];
    t.route_minarr = t.route_maxdep.clone();
    t.trips = vec![
        TripRec {
            first_dep: 6 * 3600 + 25 * 60,
            next: NONE,
            ..Default::default()
        },
        TripRec {
            first_dep: 9 * 3600,
            next: NONE,
            ..Default::default()
        },
    ];
    t.profiles = vec![0, 0, 600, 600, 1200, 1200];
    t.stop_routes_at = vec![0, 1, 2, 3, 3];
    t.stop_routes = vec![[0, 0], [0, 1], [0, 2]];
    t.foot_out_at = vec![0; 5];
    t.foot_in_at = vec![0; 5];
    t
}
fn run(t: &Tables, bike: bool, by: bool) -> Vec<Journey> {
    let rules = [bikes::FeedRules::compile(
        &serde_json::from_value(json!({"default":"yes","rules":[{"modes":["rail"],"days":"Mo-Fr","times":["06:30-09:00"],"bikes":"no"}]})).unwrap(),
    )
    .unwrap()];
    let zones = [chrono_tz::UTC];
    let ask = plan::Ask {
        access: &[(0, 0)],
        egress: &[(2, 0)],
        bike,
        step_free: false,
        rules: &rules,
        zones: &zones,
        take_train: true,
        take_bus: true,
        options: 3,
    };
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    if by {
        plan::arrive_by(&mut r, &tt, &ask, 86400 + 10 * 3600).journeys
    } else {
        plan::leave_at(&mut r, &tt, &ask, 86400 + 6 * 3600).journeys
    }
}
#[test]
fn no_bike_ride_may_run_into_a_peak_in_either_direction() {
    let t = tables();
    assert_eq!(run(&t, false, false)[0].leave(), 86400 + 6 * 3600 + 25 * 60);
    for by in [false, true] {
        for j in run(&t, true, by) {
            assert!(j.leave() >= 86400 + 9 * 3600, "{j:?}");
        }
    }
    assert!(!run(&t, true, false).is_empty());
    assert!(!run(&t, true, true).is_empty());
}
#[test]
fn backward_skips_the_latest_trip_when_it_refuses_bikes() {
    let mut t = tables();
    t.trips[1].bikes = bikes::NO;
    let tt = t.view();
    let mut r = Raptor::new(&tt, 2);
    let ok = |c: u32, _: i64, _: usize, _: usize| tt.trips[c as usize].bikes != bikes::NO;
    let js = r.backward(
        &tt,
        &Query {
            access: &[(0, 0)],
            egress: &[(2, 0)],
            time: 86400 + 10 * 3600,
            horizon: 86400,
            rides: 1,
            route_ok: &|_| true,
            trip_ok: &ok,
        },
    );
    assert_eq!(js[0].leave(), 86400 + 6 * 3600 + 25 * 60);
}
#[test]
fn walking_cannot_erase_a_ride_arrival_or_chain_in_a_round() {
    let mut t = tables();
    // The ride reaches 1 at +10 min, 2 at +20. A one-minute walk from 1
    // improves 2, but must keep 2 available as a place to get off.
    t.foot_out_at = vec![0, 0, 1, 2, 2];
    t.foot_out = vec![[2, 60], [3, 60]];
    let tt = t.view();
    let mut r = Raptor::new(&tt, 2);
    let q = Query {
        access: &[(0, 0)],
        egress: &[(2, 0), (3, 0)],
        time: 86400 + 6 * 3600,
        horizon: 86400 + 10 * 3600,
        rides: 1,
        route_ok: &|_| true,
        trip_ok: &|_, _, _, _| true,
    };
    let js = r.forward(&tt, &q);
    assert!(!js.is_empty());
    assert_eq!(js[0].arrive(), 86400 + 6 * 3600 + 45 * 60);
    assert!(
        js.iter()
            .all(|j| !j.legs.windows(2).any(|w| matches!((&w[0], &w[1]), (Leg::Walk { .. }, Leg::Walk { .. }))))
    );
}
#[test]
fn non_ascii_iso_inputs_never_panic() {
    for c in ["é", "İ", "🚲", "中", "\u{0307}"] {
        for i in 0..=25 {
            let mut s = "2026-11-02T06:40:00-06:00".to_string();
            s.insert_str(i.min(s.len()), c);
            assert_eq!(plan::parse_iso(&s), None, "{s}");
        }
    }
    assert_eq!(plan::parse_iso("2026-11-02T06:4é-06:00"), None);
}
