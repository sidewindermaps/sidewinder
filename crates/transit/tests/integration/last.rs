use chrono::NaiveDate;
use serde_json::json;
use sidewinder_transit::{build::day_origin, last, plan, raptor::Raptor, tt::*};

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}
fn fixture(day: NaiveDate, zone: chrono_tz::Tz, departures: &[(i64, u32)]) -> Tables {
    let t0 = (day - chrono::Days::new(1)).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
    let mut t = Tables {
        meta: json!({"format":FORMAT,"t0":t0,"timeZones":[zone.name()],"feeds":[{"validFrom":(day-chrono::Days::new(1)).to_string(),"validTo":(day+chrono::Days::new(7)).to_string()}]}),
        stops: vec![StopRec::default(); 2],
        stations: vec![StationRec::default()],
        station_stops: vec![0, 1],
        stop_change: vec![0; 2],
        lines: vec![LineRec::default()],
        route_stop: vec![0, 1],
        route_flags: vec![BOARD | ALIGHT; 2],
        route_maxdep: vec![0, 600],
        route_minarr: vec![0, 600],
        route_shape_at: vec![0; 2],
        profiles: vec![0, 0, 600, 600],
        stop_routes_at: vec![0, 1, 2],
        stop_routes: vec![[0, 0], [0, 1]],
        foot_out_at: vec![0; 3],
        foot_in_at: vec![0; 3],
        link_foot: vec![LinkRec::default(); 2],
        link_bike: vec![LinkRec::default(); 2],
        shape_at: vec![0],
        str_offsets: vec![0, 0],
        gtfs_trip_id: vec![0],
        ..Default::default()
    };
    let mut rows: Vec<_> = departures
        .iter()
        .map(|&(offset, start)| {
            let d = day + chrono::Duration::days(offset);
            let abs = day_origin(zone, d) + i64::from(start) - t0;
            let utcday = abs.div_euclid(86400);
            let mut days = [0; 2];
            days[utcday as usize / 64] |= 1 << (utcday % 64);
            let mut dates = [0; 2];
            let i = offset + 1;
            dates[i as usize / 64] |= 1 << (i % 64);
            (
                abs.rem_euclid(86400) as u32,
                days,
                Provenance {
                    dates,
                    start,
                    zone: 0,
                    timing: 0,
                },
            )
        })
        .collect();
    rows.sort_by_key(|r| r.0);
    let mut union = [0; 2];
    for (first_dep, days, p) in rows {
        for i in 0..2 {
            union[i] |= days[i];
        }
        let id = t.day_sets.len() as u32;
        t.day_sets.push(days);
        t.trips.push(TripRec {
            first_dep,
            days: id,
            next: NONE,
            ..Default::default()
        });
        t.provenance.push(p);
    }
    let union_id = t.day_sets.len() as u32;
    t.day_sets.push(union);
    t.routes.push(RouteRec {
        n_stops: 2,
        n_trips: t.trips.len() as u32,
        days: union_id,
        shape: NONE,
        ..Default::default()
    });
    t
}
fn answer(t: &Tables, d: NaiveDate, z: chrono_tz::Tz) -> serde_json::Value {
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let q = last::Query {
        access: &[(0, 60)],
        egress: &[(1, 60)],
        date: d,
        zone: z,
    };
    last::assess(&tt, &mut r, &q, |_| true, || false).unwrap().value
}
#[test]
fn real_last_and_nothing_that_day() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let t = fixture(d, z, &[(0, 8 * 3600), (0, 23 * 3600), (1, 8 * 3600)]);
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(plan::parse_iso(a["departure"].as_str().unwrap()).unwrap(), day_origin(z, d) + 23 * 3600 - 60);
    assert_eq!(answer(&fixture(d, z, &[(1, 8 * 3600)]), d, z)["status"], "noService");
}
#[test]
fn overnight_and_frequency_precision() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let rows: Vec<_> = (0..2).flat_map(|d| (0..24).map(move |h| (d, h * 3600))).collect();
    let t = fixture(d, z, &rows);
    assert_eq!(answer(&t, d, z)["status"], "throughNight");
    let mut t = fixture(d, z, &[(0, 23 * 3600)]);
    t.provenance[0].timing = 1;
    assert_eq!(answer(&t, d, z)["status"], "lastDeparture");
    t.provenance[0].timing = 2;
    assert_eq!(answer(&t, d, z)["reason"], "headway_service_has_no_exact_departure");
}
#[test]
fn original_date_survives_midnight_collision_and_both_dst_changes() {
    for ds in ["2026-11-01", "2026-03-08"] {
        let d = date(ds);
        let z = chrono_tz::America::Chicago;
        let t = fixture(d, z, &[(0, 25 * 3600), (1, 3600), (1, 8 * 3600)]);
        let a = answer(&t, d, z);
        assert_eq!(a["status"], "lastDeparture", "{a}");
        assert_eq!(plan::parse_iso(a["departure"].as_str().unwrap()).unwrap(), day_origin(z, d) + 25 * 3600 - 60);
        let eve = d.pred_opt().unwrap();
        let rows: Vec<_> = (0..2).flat_map(|d| (0..24).map(move |h| (d, h * 3600))).collect();
        assert_eq!(answer(&fixture(eve, z, &rows), eve, z)["status"], "throughNight");
    }
}
#[test]
fn held_feed_and_old_file_fail_closed() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let mut t = fixture(d, z, &[(0, 23 * 3600)]);
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let a = last::assess(
        &tt,
        &mut r,
        &last::Query {
            access: &[(0, 60)],
            egress: &[(1, 60)],
            date: d,
            zone: z,
        },
        |_| false,
        || false,
    )
    .unwrap();
    assert_eq!(a.value["status"], "noService");
    assert!(a.feeds.is_empty());
    t.provenance.clear();
    assert_eq!(answer(&t, d, z)["reason"], "missing_service_provenance");
}
#[test]
fn optional_section_roundtrip_and_legacy_section_reader() {
    let d = date("2026-11-02");
    let t = fixture(d, chrono_tz::UTC, &[(0, 23 * 3600)]);
    let path = std::env::temp_dir().join(format!("last-{}.transit", std::process::id()));
    let new_size = t.write(&path).unwrap();
    let loaded = Timetable::load(&path).unwrap();
    assert_eq!(loaded.provenance.len(), 1);
    // The unchanged pre-feature sections reader accepts unknown names. A
    // legacy consumer requests only its known sections, leaving this one alone.
    let found = sidewinder_core::sections::read(&path, MAGIC).unwrap();
    assert_eq!(found["trips"], bytemuck::cast_slice::<TripRec, u8>(&t.trips));
    let old_path = path.with_extension("old.transit");
    let mut legacy = t.clone();
    legacy.provenance.clear();
    let old_size = legacy.write(&old_path).unwrap();
    let old = Timetable::load(&old_path).unwrap();
    assert!(old.provenance.is_empty());
    assert_eq!(Tables::from_view(&loaded).provenance.len(), 1);
    println!("last-departure fixture bytes old={old_size} new={new_size}");
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(old_path).unwrap();
}
#[test]
fn fixture_latency() {
    let d = date("2026-11-02");
    let t = fixture(d, chrono_tz::UTC, &[(0, 23 * 3600), (1, 8 * 3600)]);
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        assert_eq!(answer(&t, d, chrono_tz::UTC)["status"], "lastDeparture");
    }
    println!("last-departure fixture mean microseconds {}", start.elapsed().as_micros() as f64 / 1000.0);
}

#[test]
fn first_ride_date_does_not_filter_next_day_transfer() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let mut t = fixture(d, z, &[(0, 23 * 3600 + 50 * 60)]);
    let later = fixture(d, z, &[(1, 5 * 60)]);
    t.stops.push(StopRec::default());
    t.stop_change.push(0);
    t.link_foot.push(LinkRec::default());
    t.link_bike.push(LinkRec::default());
    t.station_stops.push(2);
    t.foot_out_at.push(0);
    t.foot_in_at.push(0);
    let day_id = t.day_sets.len() as u32;
    t.day_sets.push(later.day_sets[0]);
    t.trips.push(TripRec {
        days: day_id,
        ..later.trips[0]
    });
    t.provenance.push(later.provenance[0]);
    t.routes.push(RouteRec {
        stops_at: 2,
        trips_at: 1,
        n_trips: 1,
        n_stops: 2,
        days: day_id,
        shape: NONE,
        ..Default::default()
    });
    t.route_stop.extend([1, 2]);
    t.route_flags.extend([BOARD | ALIGHT; 2]);
    t.route_maxdep.extend([0, 600]);
    t.route_minarr.extend([0, 600]);
    t.route_shape_at.extend([0; 2]);
    t.stop_routes_at = vec![0, 1, 3, 4];
    t.stop_routes = vec![[0, 0], [0, 1], [1, 0], [1, 1]];
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let a = last::assess(
        &tt,
        &mut r,
        &last::Query {
            access: &[(0, 60)],
            egress: &[(2, 60)],
            date: d,
            zone: z,
        },
        |_| true,
        || false,
    )
    .unwrap()
    .value;
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(
        plan::parse_iso(a["departure"].as_str().unwrap()).unwrap(),
        day_origin(z, d) + 23 * 3600 + 49 * 60
    );
}

#[test]
fn next_service_day_extends_the_last_departure() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    let t = fixture(d, z, &[(0, 23 * 3600), (1, 30 * 60)]);
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["serviceDay"], "2026-11-06");
    assert_eq!(a["departure"], "2026-11-07T00:29:00+00:00");
}

#[test]
fn overnight_gap_stops_next_service_day_extension() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    // Last late-night departure is 00:30 (leave 00:29), then a 3h30m overnight
    // shutdown before 04:00 and 05:51 morning service: neither morning trip is
    // claimed as tonight's last departure.
    let t = fixture(d, z, &[(0, 23 * 3600), (1, 30 * 60), (1, 4 * 3600), (1, 5 * 3600 + 51 * 60)]);
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-07T00:29:00+00:00");
}

#[test]
fn overnight_gap_over_two_hours_across_four_am_is_not_through_night() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    // Last night trip at 00:35 (on serviceDay as 24:35), then 3h20m of no
    // service until an early 03:55 morning trip and 05:45 commuter service.
    // Fixed two-hour bins [00:00,02:00), [02:00,04:00), [04:00,06:00) were all
    // non-empty, but the gap exceeds two hours so this is not throughNight.
    let t = fixture(
        d,
        z,
        &[
            (0, 23 * 3600),
            (0, 24 * 3600 + 35 * 60),
            (1, 3 * 3600 + 55 * 60),
            (1, 5 * 3600 + 45 * 60),
            (1, 6 * 3600 + 30 * 60),
        ],
    );
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-07T00:34:00+00:00");
}

#[test]
fn continuous_next_day_late_night_extends_until_break_and_respects_two_hour_boundary() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    // Next-service-day trips continue at 00:30 and 01:45 (each <= 2h after the
    // last), then stop for 3h45m before 05:30 morning service.
    let t = fixture(d, z, &[(0, 23 * 3600 + 30 * 60), (1, 30 * 60), (1, 3600 + 45 * 60), (1, 5 * 3600 + 30 * 60)]);
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-07T01:44:00+00:00");

    // Exact two-hour headways from midnight through 06:00 are throughNight.
    let exact_two_h = fixture(d, z, &[(0, 22 * 3600), (1, 60), (1, 2 * 3600 + 60), (1, 4 * 3600 + 60), (1, 6 * 3600 + 60)]);
    assert_eq!(answer(&exact_two_h, d, z)["status"], "throughNight");

    // One minute over two hours breaks continuity at 00:00.
    let two_h_one_m = fixture(d, z, &[(0, 22 * 3600), (1, 60), (1, 2 * 3600 + 120), (1, 4 * 3600 + 60), (1, 6 * 3600 + 60)]);
    let a = answer(&two_h_one_m, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-07T00:00:00+00:00");
}

#[test]
fn midnight_straddling_access_and_cross_timezone_evening_trips_are_found() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    // With a 15-minute access walk, a 00:05 trip on the next service day
    // leaves the origin at 23:50 (before midnight) and must beat 23:00.
    let t = fixture(d, z, &[(0, 23 * 3600), (1, 5 * 60), (1, 5 * 3600 + 30 * 60)]);
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let a = last::assess(
        &tt,
        &mut r,
        &last::Query {
            access: &[(0, 900)],
            egress: &[(1, 60)],
            date: d,
            zone: z,
        },
        |_| true,
        || false,
    )
    .unwrap()
    .value;
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-06T23:50:00+00:00");

    // A feed in America/New_York serving an America/Chicago origin encodes a
    // 23:25 CST departure as 00:25 EST on the next GTFS service date. Yesterday's
    // 25:00 trip (00:00 CST on `d`) must not be claimed either.
    let d = date("2026-11-19");
    let east = chrono_tz::America::New_York;
    let central = chrono_tz::America::Chicago;
    let mut t = fixture(d, east, &[(-1, 25 * 3600), (0, 21 * 3600 + 5 * 60), (1, 25 * 60), (1, 6 * 3600 + 30 * 60)]);
    t.meta["feeds"][0]["validFrom"] = json!("2026-11-17");
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let a = last::assess(
        &tt,
        &mut r,
        &last::Query {
            access: &[(0, 60)],
            egress: &[(1, 60)],
            date: d,
            zone: central,
        },
        |_| true,
        || false,
    )
    .unwrap()
    .value;
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-20T05:24:00+00:00");
}

#[test]
fn multi_ride_last_departure_reports_earliest_arrival_for_that_departure() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    // Leg 1: stop 0 -> stop 1 at 23:30 -> 23:40 (on serviceDay).
    // Leg 2: stop 1 -> stop 2 at 23:50 -> 00:00 AND 01:30 -> 01:40 (both within 3 h).
    // Backward search from a loose deadline would pick 01:30 -> 01:40; the
    // answer must report the earliest arrival for leaving at 23:29 (00:01).
    let mut t = fixture(d, z, &[(0, 23 * 3600 + 30 * 60)]);
    let leg2 = fixture(d, z, &[(0, 23 * 3600 + 50 * 60), (1, 90 * 60)]);
    t.stops.push(StopRec::default());
    t.stop_change.push(0);
    t.link_foot.push(LinkRec::default());
    t.link_bike.push(LinkRec::default());
    t.station_stops.push(2);
    t.foot_out_at.push(0);
    t.foot_in_at.push(0);
    let mut union = [0u64; 2];
    for (ti, trip) in leg2.trips.iter().enumerate() {
        let days = leg2.day_sets[trip.days as usize];
        for i in 0..2 {
            union[i] |= days[i];
        }
        let day_id = t.day_sets.len() as u32;
        t.day_sets.push(days);
        t.trips.push(TripRec { days: day_id, ..*trip });
        t.provenance.push(leg2.provenance[ti]);
    }
    let union_id = t.day_sets.len() as u32;
    t.day_sets.push(union);
    t.routes.push(RouteRec {
        stops_at: 2,
        trips_at: 1,
        n_trips: 2,
        n_stops: 2,
        days: union_id,
        shape: NONE,
        ..Default::default()
    });
    t.route_stop.extend([1, 2]);
    t.route_flags.extend([BOARD | ALIGHT; 2]);
    t.route_maxdep.extend([0, 600]);
    t.route_minarr.extend([0, 600]);
    t.route_shape_at.extend([0; 2]);
    t.stop_routes_at = vec![0, 1, 3, 4];
    t.stop_routes = vec![[0, 0], [0, 1], [1, 0], [1, 1]];
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    let a = last::assess(
        &tt,
        &mut r,
        &last::Query {
            access: &[(0, 60)],
            egress: &[(2, 60)],
            date: d,
            zone: z,
        },
        |_| true,
        || false,
    )
    .unwrap()
    .value;
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-06T23:29:00+00:00");
    assert_eq!(a["arrival"], "2026-11-07T00:01:00+00:00");
}

#[test]
fn dst_nights_with_overnight_gap_do_not_claim_morning_service() {
    let z = chrono_tz::America::Chicago;
    // Spring-forward (2026-03-07 -> 2026-03-08, 5 elapsed hours 00:00-06:00)
    // and fall-back (2026-10-31 -> 2026-11-01, 7 elapsed hours 00:00-06:00).
    for ds in ["2026-03-07", "2026-10-31"] {
        let d = date(ds);
        let t = fixture(d, z, &[(0, 23 * 3600), (0, 24 * 3600 + 30 * 60), (1, 5 * 3600 + 30 * 60)]);
        let a = answer(&t, d, z);
        assert_eq!(a["status"], "lastDeparture", "{ds}: {a}");
        assert_eq!(
            plan::parse_iso(a["departure"].as_str().unwrap()).unwrap(),
            day_origin(z, d) + 24 * 3600 + 30 * 60 - 60
        );
    }
}

#[test]
fn long_journey_cannot_be_claimed_as_last() {
    let d = date("2026-11-06");
    let z = chrono_tz::UTC;
    let duration = plan::HORIZON_S as u32 + 1;
    // Every ride on the route takes longer than the limit: no journey within
    // it connects the ends, which the bounds prove without a search.
    for rows in [vec![(0, 23 * 3600)], vec![(0, 23 * 3600), (1, 30 * 60)]] {
        let mut t = fixture(d, z, &rows);
        t.profiles = vec![0, 0, duration, duration];
        t.route_maxdep[1] = duration;
        t.route_minarr[1] = duration;
        let a = answer(&t, d, z);
        assert_eq!(a["status"], "noService", "{a}");
        assert!(a.get("departure").is_none(), "{a}");
    }
    // A quick 22:00 and a slow 23:00: the 23:00 is too long to count, so the
    // 22:00 is the last within the limit.
    let mut t = fixture(d, z, &[(0, 22 * 3600), (0, 23 * 3600)]);
    t.profiles = vec![0, 0, 600, 600, 0, 0, duration, duration];
    t.trips[1].profile = 4;
    t.route_maxdep[1] = duration;
    t.route_minarr[1] = 600;
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(a["departure"], "2026-11-06T21:59:00+00:00", "{a}");
    // Five slow trains after the quick one: more than the searches that
    // narrow it down allow, so it isn't settled and nothing is claimed.
    let rows: Vec<_> = (18..24).map(|h| (0, h * 3600)).collect();
    let mut t = fixture(d, z, &rows);
    t.profiles = vec![0, 0, 600, 600, 0, 0, duration, duration];
    for trip in &mut t.trips[1..] {
        trip.profile = 4;
    }
    t.route_maxdep[1] = duration;
    t.route_minarr[1] = 600;
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "unknown", "{a}");
    assert_eq!(a["reason"], "journey_exceeds_limit", "{a}");
    t.trips.truncate(5);
    t.provenance.truncate(5);
    t.routes[0].n_trips = 5;
    assert_eq!(answer(&t, d, z)["departure"], "2026-11-06T17:59:00+00:00");
}

/// The fixture, a second feed (1), and its route over two stops of its own:
/// from stop 1 (`from_finish`) or between stops 2 and 3, far from both ends.
fn second_feed(day: NaiveDate, from_finish: bool, dropped: u64) -> Tables {
    let z = chrono_tz::UTC;
    let mut t = fixture(day, z, &[(0, 23 * 3600)]);
    t.meta["feeds"] = json!([t.meta["feeds"][0].clone(), {"validFrom": "2026-11-01", "validTo": "2026-11-09",
        "warnings": {"trips whose times go back or are missing at an end (dropped)": dropped}}]);
    for _ in 0..2 {
        t.stops.push(StopRec { feed: 1, ..Default::default() });
        t.stop_change.push(0);
        t.link_foot.push(LinkRec::default());
        t.link_bike.push(LinkRec::default());
        t.station_stops.push(t.stops.len() as u32 - 1);
        t.foot_out_at.push(0);
        t.foot_in_at.push(0);
    }
    t.lines.push(LineRec { feed: 1, ..Default::default() });
    let trip = t.trips[0];
    t.trips.push(trip);
    t.provenance.push(t.provenance[0]);
    t.routes.push(RouteRec {
        stops_at: 2,
        trips_at: 1,
        n_trips: 1,
        n_stops: 2,
        line: 1,
        days: trip.days,
        shape: NONE,
    });
    let a = if from_finish { 1 } else { 2 };
    t.route_stop.extend([a, 3]);
    t.route_flags.extend([BOARD | ALIGHT; 2]);
    t.route_maxdep.extend([0, 600]);
    t.route_minarr.extend([0, 600]);
    t.route_shape_at.extend([0; 2]);
    // Each stop's routes: [route, position].
    let mut per: Vec<Vec<[u32; 2]>> = vec![vec![[0, 0]], vec![[0, 1]], vec![], vec![[1, 1]]];
    per[a as usize].push([1, 0]);
    t.stop_routes_at = vec![0];
    t.stop_routes.clear();
    for v in per {
        t.stop_routes.extend(v);
        t.stop_routes_at.push(t.stop_routes.len() as u32);
    }
    t.view().check().unwrap();
    t
}

#[test]
fn dropped_trips_of_a_feed_out_of_reach_no_longer_refuse() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    // A feed far from both ends dropped trips: 1.2.0 refused if any route
    // of it was within six rides of both ends; this one is beyond reach.
    let a = answer(&second_feed(d, false, 3), d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    // The feed of the journey itself dropped some: it refuses.
    let mut t = second_feed(d, false, 0);
    t.meta["feeds"][0]["warnings"] = json!({"trips whose times go back or are missing at an end (dropped)": 1});
    assert_eq!(answer(&t, d, z)["reason"], "incomplete_stop_times");
    // A feed with a stop within three hours of an end refuses even with no
    // route a journey could use: a broken trip may serve that stop alone.
    let a = answer(&second_feed(d, true, 3), d, z);
    assert_eq!(a["reason"], "incomplete_stop_times", "{a}");
}

#[test]
fn headway_trip_outside_the_day_or_horizon_no_longer_refuses() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    // Every half hour 08:00-09:30, approximately, then an exact 23:00: they
    // can't run past 10:00 and ten minutes' ride.
    let rows: Vec<_> = (0..4).map(|k| (0, 8 * 3600 + k * 1800)).chain([(0, 23 * 3600)]).collect();
    let mut t = fixture(d, z, &rows);
    for p in &mut t.provenance[..4] {
        p.timing = 2;
    }
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
    assert_eq!(plan::parse_iso(a["departure"].as_str().unwrap()).unwrap(), day_origin(z, d) + 23 * 3600 - 60);
    // One generated departure says nothing of its headway: on its date, it refuses.
    let mut t = fixture(d, z, &[(0, 8 * 3600), (0, 23 * 3600)]);
    t.provenance[0].timing = 2;
    assert_eq!(answer(&t, d, z)["reason"], "headway_service_has_no_exact_departure");
    // Headways three days on only: it answers.
    let mut t = fixture(d, z, &[(3, 22 * 3600), (0, 23 * 3600)]);
    // Sorted by time of day: the 22:00 three days on is the first trip.
    t.provenance[0].timing = 2;
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "lastDeparture", "{a}");
}

#[test]
fn headway_only_last_leg_stays_unknown() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    // Only headways: nothing exact to claim, and "no service" isn't true.
    let mut t = fixture(d, z, &[(0, 22 * 3600), (0, 23 * 3600)]);
    for p in &mut t.provenance {
        p.timing = 2;
    }
    let a = answer(&t, d, z);
    assert_eq!(a["reason"], "headway_service_has_no_exact_departure", "{a}");
    // An exact 20:00 before them: the headways could still run later.
    let mut t = fixture(d, z, &[(0, 20 * 3600), (0, 22 * 3600), (0, 23 * 3600)]);
    t.provenance[1].timing = 2;
    t.provenance[2].timing = 2;
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "unknown", "{a}");
    assert_eq!(a["reason"], "headway_service_has_no_exact_departure", "{a}");
}

#[test]
fn a_service_day_trip_after_the_night_is_not_claimed() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    // The service day's last trip is at 31:00, 07:00 the next morning.
    let t = fixture(d, z, &[(0, 22 * 3600), (0, 31 * 3600)]);
    let a = answer(&t, d, z);
    assert_eq!(a["status"], "unknown", "{a}");
    assert_eq!(a["reason"], "service_day_exceeds_horizon", "{a}");
    // At 29:30, 05:30, it's still the night's.
    let t = fixture(d, z, &[(0, 22 * 3600), (0, 29 * 3600 + 1800)]);
    assert_eq!(answer(&t, d, z)["departure"], "2026-11-03T05:29:00+00:00");
}

#[test]
fn a_feed_whose_calendar_ran_out_still_refuses() {
    // The trips ran around 2026-11-02 and the feed's calendar ends on the
    // 4th: asked about the 9th, its routes no longer run, but its silence
    // isn't "no service".
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let mut t = fixture(d, z, &[(0, 23 * 3600)]);
    t.meta["feeds"][0]["validTo"] = json!("2026-11-04");
    let a = answer(&t, date("2026-11-09"), z);
    assert_eq!(a["reason"], "incomplete_calendar", "{a}");
}

#[test]
fn assess_rejects_max_date_and_out_of_range_t0_cleanly() {
    let d = date("2026-11-02");
    let z = chrono_tz::UTC;
    let mut t = fixture(d, z, &[(0, 23 * 3600)]);
    {
        let tt = t.view();
        let mut r = Raptor::new(&tt, 7);
        assert!(
            last::assess(
                &tt,
                &mut r,
                &last::Query {
                    access: &[(0, 60)],
                    egress: &[(1, 60)],
                    date: NaiveDate::MAX,
                    zone: z,
                },
                |_| true,
                || false,
            )
            .is_err()
        );
    }
    t.meta["t0"] = json!(i64::MAX);
    let tt = t.view();
    let mut r = Raptor::new(&tt, 7);
    assert!(
        last::assess(
            &tt,
            &mut r,
            &last::Query {
                access: &[(0, 60)],
                egress: &[(1, 60)],
                date: d,
                zone: z,
            },
            |_| true,
            || false,
        )
        .is_err()
    );
}
