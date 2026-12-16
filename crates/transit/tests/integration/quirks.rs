//! GTFS feed edge cases and RAPTOR search on the synthetic test fixtures
//! (`tests/fixtures/transit/`).

use chrono::TimeZone;
use sidewinder_transit::build::{Builder, Source};
use sidewinder_transit::ledger::Ledger;
use sidewinder_transit::raptor::{Leg, Query, Raptor};
use sidewinder_transit::tt::{self, Tables, Timetable};
use std::path::PathBuf;
use std::sync::OnceLock;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/transit")
}

fn built() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let ledger = Ledger::read(&fixtures().join("feeds.json")).unwrap();
        let entry = ledger.feeds.iter().find(|f| f.id == "quirks").unwrap();
        // Day 0 is 31 October, the day before the clocks change.
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut b = Builder::new(date).unwrap();
        b.add(&Source {
            entry,
            path: fixtures().join("quirks"),
        })
        .unwrap();
        b.finish("fixture", date).unwrap().0
    })
}

fn tt() -> Timetable<'static> {
    built().view()
}

/// The timetable's trips of a GTFS trip.
fn trips_of(tt: &Timetable, id: &str) -> Vec<u32> {
    (0..tt.trips.len() as u32)
        .filter(|&t| tt.str(tt.gtfs_trip_id[tt.trips[t as usize].gtfs as usize]) == id)
        .collect()
}

fn route_of(tt: &Timetable, trip: u32) -> u32 {
    tt.routes.partition_point(|r| r.trips_at + r.n_trips <= trip) as u32
}

fn stop(tt: &Timetable, name: &str) -> u32 {
    (0..tt.stops.len() as u32)
        .find(|&s| tt.str(tt.stops[s as usize].name) == name)
        .unwrap_or_else(|| panic!("no stop {name}"))
}

fn warning(tt: &Timetable, what: &str) -> u64 {
    tt.meta["feeds"][0]["warnings"][what].as_u64().unwrap_or(0)
}

/// Seconds after t0 of a local time in St. Louis.
fn at(tt: &Timetable, y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    chrono_tz::America::Chicago.with_ymd_and_hms(y, m, d, h, min, 0).unwrap().timestamp() - tt.t0
}

#[test]
fn bom_spaces_and_a_byte_that_isnt_utf8_are_read() {
    let tt = tt();
    // The agency's time zone came through a BOM and spaces after commas.
    assert_eq!(tt.meta["timeZones"][0], "America/Chicago");
    // Windows-1252 in a name: replaced, not an error.
    assert!((0..tt.stops.len() as u32).any(|s| tt.str(tt.stops[s as usize].name).contains('\u{fffd}')));
}

#[test]
fn a_clock_change_makes_two_utc_versions_of_a_trip() {
    let tt = tt();
    let t1 = trips_of(&tt, "T1");
    let mut deps: Vec<u32> = t1.iter().map(|&t| tt.trips[t as usize].first_dep).collect();
    deps.sort();
    // 07:00 CDT is 12:00 UTC (31 October); 07:00 CST is 13:00 UTC.
    assert_eq!(deps, vec![12 * 3600, 13 * 3600]);
}

#[test]
fn times_past_midnight_run_into_the_next_day() {
    let tt = tt();
    let t6 = trips_of(&tt, "T6");
    assert!(!t6.is_empty());
    // 25:10 CST on a service day is 07:10 UTC the next day.
    assert!(t6.iter().any(|&t| tt.trips[t as usize].first_dep == 7 * 3600 + 600));
}

#[test]
fn services_only_in_calendar_dates_and_removed_days() {
    let tt = tt();
    let t3 = trips_of(&tt, "T3");
    assert_eq!(t3.len(), 1);
    // Day 0 is 31 October: 2 and 3 November are days 2 and 3.
    let days: Vec<i64> = (0..10).filter(|&d| tt.runs(t3[0], d)).collect();
    assert_eq!(days, vec![2, 3]);
    // WK doesn't run on 5 November (day 5): 07:00 CST is still that UTC day.
    let t1 = trips_of(&tt, "T1");
    assert!(t1.iter().all(|&t| !tt.runs(t, 5)));
    assert!(t1.iter().any(|&t| tt.runs(t, 4)));
}

#[test]
fn missing_times_are_filled_in_and_trips_that_go_back_are_dropped() {
    let tt = tt();
    let t7 = trips_of(&tt, "T7")[0];
    // 09:00 to 09:12 over three gaps: 09:04 and 09:08.
    assert_eq!(tt.at(t7, 0, 1).0 - tt.at(t7, 0, 0).1, 240);
    assert_eq!(tt.at(t7, 0, 2).0 - tt.at(t7, 0, 0).1, 480);
    assert!(trips_of(&tt, "T8").is_empty());
    assert_eq!(warning(&tt, "trips whose times go back or are missing at an end (dropped)"), 1);
}

#[test]
fn stops_at_zero_zero_are_skipped_and_the_trip_runs_through() {
    let tt = tt();
    let t12 = trips_of(&tt, "T12")[0];
    let stops: Vec<&str> = tt.route_stops(route_of(&tt, t12)).iter().map(|&s| tt.str(tt.stops[s as usize].name)).collect();
    assert_eq!(stops.len(), 2);
    assert!(!stops.iter().any(|s| s.contains("Nowhere")));
    assert_eq!(warning(&tt, "stops at 0,0 (not boardable)"), 1);
}

#[test]
fn boarding_by_phone_only_isnt_offered() {
    let tt = tt();
    let t11 = trips_of(&tt, "T11")[0];
    let r = &tt.routes[route_of(&tt, t11) as usize];
    assert_eq!(tt.route_flags[r.stops_at as usize] & tt::BOARD, 0);
    assert_ne!(tt.route_flags[r.stops_at as usize + 1] & tt::BOARD, 0);
}

#[test]
fn overtaking_splits_a_pattern_into_routes() {
    let tt = tt();
    let (t4, t5) = (trips_of(&tt, "T4")[0], trips_of(&tt, "T5")[0]);
    assert_ne!(route_of(&tt, t4), route_of(&tt, t5), "T5 overtakes T4");
    assert_eq!(tt.meta["stats"]["routesSplitForOvertaking"], 1);
}

#[test]
fn headsigns_names_and_excluded_agencies() {
    let tt = tt();
    let t1 = trips_of(&tt, "T1")[0];
    assert_eq!(tt.str(tt.trips[t1 as usize].headsign), "To Quirk Station", "the stop headsign, from capitals");
    let t3 = trips_of(&tt, "T3")[0];
    assert_eq!(tt.str(tt.trips[t3 as usize].headsign), "Quirk Line to Six");
    stop(&tt, "Grand & Gravois");
    assert!(trips_of(&tt, "T9").is_empty(), "the international agency is left out");
    let line = tt.line_of(route_of(&tt, t1));
    assert_eq!(tt.str(line.name), "Bus 1");
    let rail = tt.line_of(route_of(&tt, t3));
    assert_eq!((tt.str(rail.name), rail.color), ("Quirk Line", 0x0133_6699));
}

#[test]
fn frequencies_become_trips_and_blocks_continue() {
    let tt = tt();
    // Three an hour from 06:00, on each side of the clock change.
    let mut deps: Vec<u32> = trips_of(&tt, "T10").iter().map(|&t| tt.trips[t as usize].first_dep % 3600).collect();
    deps.sort();
    deps.dedup();
    assert_eq!(deps, vec![0, 1200, 2400]);
    let t1 = trips_of(&tt, "T1");
    let t2 = trips_of(&tt, "T2");
    assert!(t1.iter().all(|&t| t2.contains(&tt.trips[t as usize].next)), "T1 continues as T2");
}

#[test]
fn transfer_rules_are_kept() {
    let tt = tt();
    let (g3, g5) = (tt.trips[trips_of(&tt, "T3")[0] as usize].gtfs, tt.trips[trips_of(&tt, "T5")[0] as usize].gtfs);
    assert_eq!(tt.trip_rule(g3, g5).map(|r| r.kind), Some(3));
    assert_eq!(warning(&tt, "transfer rules between stops"), 1);
}

fn ok_route(_: u32) -> bool {
    true
}

fn ok_trip(_: u32, _: i64, _: usize, _: usize) -> bool {
    true
}

#[test]
fn raptor_forward_and_backward_agree() {
    let tt = tt();
    let (s2, s6) = (stop(&tt, "Grand & Humphrey"), stop(&tt, "Quirk Station Rail"));
    let mut r = Raptor::new(&tt, 7);
    let t = at(&tt, 2026, 11, 2, 8, 15);
    let q = Query {
        access: &[(s2, 0)],
        egress: &[(s6, 0)],
        time: t,
        rides: 6,
        horizon: t + 3 * 3600,
        route_ok: &ok_route,
        trip_ok: &ok_trip,
    };
    let fwd = r.forward(&tt, &q);
    // T5 leaves after T4 and gets there first.
    assert_eq!(fwd.last().unwrap().arrive(), at(&tt, 2026, 11, 2, 8, 33));
    let by = at(&tt, 2026, 11, 2, 8, 40);
    let bwd = r.backward(
        &tt,
        &Query {
            time: by,
            horizon: by - 3 * 3600,
            ..q
        },
    );
    assert_eq!(bwd.last().unwrap().leave(), at(&tt, 2026, 11, 2, 8, 25));
    // And again forward: the arrays reset between directions.
    assert_eq!(r.forward(&tt, &q).last().unwrap().arrive(), at(&tt, 2026, 11, 2, 8, 33));
}

#[test]
fn a_block_is_one_ride() {
    let tt = tt();
    let (s1, s7) = (
        stop(&tt, "Grand & Gravois"),
        (0..tt.stops.len() as u32)
            .find(|&s| tt.str(tt.stops[s as usize].name).starts_with("Grand Caf"))
            .unwrap(),
    );
    let mut r = Raptor::new(&tt, 7);
    let t = at(&tt, 2026, 11, 2, 6, 59);
    let js = r.forward(
        &tt,
        &Query {
            access: &[(s1, 0)],
            egress: &[(s7, 0)],
            time: t,
            rides: 6,
            horizon: t + 3 * 3600,
            route_ok: &ok_route,
            trip_ok: &ok_trip,
        },
    );
    let j = js.last().unwrap();
    assert_eq!(j.arrive(), at(&tt, 2026, 11, 2, 7, 31));
    let rides: Vec<bool> = j
        .legs
        .iter()
        .filter_map(|l| if let Leg::Ride { seated, .. } = l { Some(*seated) } else { None })
        .collect();
    assert_eq!(rides, vec![false, true], "stays on as T1 becomes T2");
    assert_eq!(j.rides(), 1);
}

#[test]
fn bikes_by_the_feed_and_the_agencys_rules() {
    let tt = tt();
    let rules = vec![sidewinder_transit::bikes::FeedRules::compile(&serde_json::from_value(tt.meta["bikeRules"][0].clone()).unwrap()).unwrap()];
    let zones = vec![chrono_tz::America::Chicago];
    let t3 = trips_of(&tt, "T3")[0];
    let t5 = trips_of(&tt, "T5")[0];
    let (r3, r5) = (route_of(&tt, t3), route_of(&tt, t5));
    let s2 = tt.route_stops(r5)[0];
    let line = tt.routes[r5 as usize].line;
    // The feed says no for T3, whatever the time.
    assert_eq!(
        sidewinder_transit::plan::bikes_on(&tt, &rules, &zones, t3, s2, tt.routes[r3 as usize].line, at(&tt, 2026, 11, 2, 12, 0)),
        sidewinder_transit::bikes::NO
    );
    // T5 doesn't say: the rule keeps bikes off rail 07:00-09:00 on weekdays.
    assert_eq!(
        sidewinder_transit::plan::bikes_on(&tt, &rules, &zones, t5, s2, line, at(&tt, 2026, 11, 2, 8, 25)),
        sidewinder_transit::bikes::NO
    );
    assert_eq!(
        sidewinder_transit::plan::bikes_on(&tt, &rules, &zones, t5, s2, line, at(&tt, 2026, 11, 2, 9, 25)),
        sidewinder_transit::bikes::YES
    );
}

#[test]
fn the_file_round_trips() {
    let path = std::env::temp_dir().join(format!("quirks-{}.transit", std::process::id()));
    built().write(&path).unwrap();
    let back = Timetable::load(&path).unwrap();
    assert_eq!(back.trips.len(), built().trips.len());
    assert_eq!(back.foot_kind, built().foot_kind);
    assert_eq!(back.str(back.stops[0].name), built().view().str(built().stops[0].name));
    std::fs::remove_file(&path).ok();
}

#[test]
fn corrupt_fixture_contents_are_refused_at_load() {
    for which in 0..20 {
        let mut t = built().clone();
        match which {
            0 => t.stop_routes[0][0] = u32::MAX,
            1 => t.stop_routes[0][1] = u32::MAX,
            2 => {
                t.foot_out.push([u32::MAX, 60]);
                *t.foot_out_at.last_mut().unwrap() += 1;
            }
            3 => {
                t.foot_in.push([u32::MAX, 60]);
                *t.foot_in_at.last_mut().unwrap() += 1;
            }
            4 => t.str_offsets[1] = u32::MAX,
            5 => {
                t.shape_at = vec![0, 2, 1, 0];
            }
            6 => {
                t.meta["map"] = serde_json::json!({"stretches": 1});
                t.link_foot[0].edge = 1;
            }
            7 => t.stop_routes_at[1] = u32::MAX,
            8 => t.local_foot = vec![Default::default(); t.stops.len() + 1],
            18 => t.foot_kind.push(0),
            19 => {
                t.foot_out.push([0, 60]);
                *t.foot_out_at.last_mut().unwrap() += 1;
                t.foot_kind.push(3);
            }
            9 => t.local_bike = vec![Default::default(); t.stops.len() + 1],
            _ => {
                let mut links = vec![sidewinder_transit::tt::LinkRec::default(); t.stops.len()];
                links[0].edge = u32::from(which >= 16);
                links[0].t = match which {
                    10 | 11 => f32::NAN,
                    12 | 13 => -0.1,
                    14 | 15 => 1.1,
                    _ => 0.5,
                };
                t.meta["map"] = serde_json::json!({"stretches": 1});
                if which % 2 == 0 {
                    t.local_foot = links;
                } else {
                    t.local_bike = links;
                }
            }
        }
        let path = std::env::temp_dir().join(format!("corrupt-{}-{which}.transit", std::process::id()));
        t.write(&path).unwrap();
        assert!(Timetable::load(&path).is_err(), "corruption {which}");
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn format_two_local_links_round_trip_and_absent_sections_still_load() {
    let mut t = built().clone();
    t.meta["map"] = serde_json::json!({"stretches": 1});
    t.local_foot = vec![Default::default(); t.stops.len()];
    t.local_bike = t.local_foot.clone();
    t.local_foot[0] = tt::LinkRec {
        edge: 0,
        t: 0.25,
        ..Default::default()
    };
    t.local_bike[0] = tt::LinkRec {
        edge: 0,
        t: 0.75,
        ..Default::default()
    };
    let path = std::env::temp_dir().join(format!("local-links-{}.transit", std::process::id()));
    t.write(&path).unwrap();
    let loaded = Timetable::load(&path).unwrap();
    assert_eq!(loaded.local_foot[0].t, 0.25);
    assert_eq!(loaded.local_bike[0].t, 0.75);
    let sections = sidewinder_core::sections::read(&path, tt::MAGIC).unwrap();
    let sections: Vec<_> = sections
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "local_foot" | "local_bike"))
        .map(|(name, bytes)| (name.as_str(), *bytes))
        .collect();
    let old = path.with_extension("old.transit");
    sidewinder_core::sections::write(&old, tt::MAGIC, &sections).unwrap();
    let loaded = Timetable::load(&old).unwrap();
    assert!(loaded.local_foot.is_empty());
    assert!(loaded.local_bike.is_empty());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(old).unwrap();
}

#[test]
fn wheelchair_values_inherit_only_unknown_platforms_and_survive_the_file() {
    let t = built();
    let tt = t.view();
    assert_eq!(tt.stops[stop(&tt, "Quirk Station Bus") as usize].wheelchair, 1);
    assert_eq!(tt.stops[stop(&tt, "Quirk Station Rail") as usize].wheelchair, 2);
    assert_eq!(tt.stops[stop(&tt, "Grand & Arsenal") as usize].wheelchair, 0);
    assert!(trips_of(&tt, "T1").iter().all(|&t| tt.trips[t as usize].wheelchair == 1));
    assert!(trips_of(&tt, "T3").iter().all(|&t| tt.trips[t as usize].wheelchair == 2));
    let path = std::env::temp_dir().join(format!("wheelchair-{}.transit", std::process::id()));
    t.write(&path).unwrap();
    let back = Timetable::load(&path).unwrap();
    assert_eq!(back.stops[stop(&back, "Quirk Station Bus") as usize].wheelchair, 1);
    std::fs::remove_file(path).unwrap();
    for format in [1, 2, 3] {
        let mut old = t.clone();
        old.meta["format"] = serde_json::json!(format);
        let path = std::env::temp_dir().join(format!("old-wheelchair-{}-{format}.transit", std::process::id()));
        old.write(&path).unwrap();
        assert!(Timetable::load(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn step_free_filters_boarding_alighting_and_trips_in_both_directions() {
    use sidewinder_transit::plan::{self, Ask};
    let original = built();
    let tt = original.view();
    let from = stop(&tt, "Grand & Humphrey");
    let to = stop(&tt, "Quirk Station Rail");
    for by in [false, true] {
        // Pin a single direct ride, then independently refuse its vehicle,
        // boarding platform or alighting platform. Unknown is still usable.
        for denied in 0..5 {
            let mut t = original.clone();
            for s in &mut t.stops {
                s.wheelchair = if denied == 4 { 0 } else { 1 };
            }
            for trip in &mut t.trips {
                trip.wheelchair = if denied == 1 {
                    2
                } else if denied == 4 {
                    0
                } else {
                    1
                };
            }
            if denied == 2 {
                t.stops[from as usize].wheelchair = 2;
            }
            if denied == 3 {
                t.stops[to as usize].wheelchair = 2;
            }
            let tt = t.view();
            let mut ask = Ask {
                access: &[(from, 0)],
                egress: &[(to, 0)],
                take_train: true,
                take_bus: false,
                bike: false,
                step_free: false,
                rules: &[],
                zones: &[],
                options: 3,
            };
            let when = at(&tt, 2026, 11, 2, 8, if by { 40 } else { 15 });
            let mut r = Raptor::new(&tt, 7);
            let run = |r: &mut Raptor, ask: &Ask| {
                if by {
                    plan::arrive_by(r, &tt, ask, when)
                } else {
                    plan::leave_at(r, &tt, ask, when)
                }
            };
            assert!(!run(&mut r, &ask).journeys.is_empty());
            ask.step_free = true;
            let found = run(&mut r, &ask);
            assert_eq!(found.journeys.is_empty(), (1..=3).contains(&denied), "direction {by}, denied {denied}");
            for j in found.journeys {
                assert_eq!(plan::known_step_free(&tt, &j), denied == 0);
            }
        }
    }
}

#[test]
fn feed_validation_builds_without_a_map() {
    let ledger = Ledger::read(&fixtures().join("feeds.json")).unwrap();
    let tables = sidewinder_transit::build::region_optional(
        &ledger,
        "fixture",
        &fixtures(),
        None,
        chrono::NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(),
        false,
    )
    .unwrap();
    assert!(!tables.trips.is_empty());
    assert!(tables.meta["linkInputs"]["stopRules"].is_array());
    assert!(tables.meta.get("links").is_none());
}

#[test]
fn stop_cleanup_is_independent_of_ledger_title_casing() {
    let ledger = Ledger::read(&fixtures().join("feeds.json")).unwrap();
    let mut entry = ledger.feeds.iter().find(|f| f.id == "quirks").unwrap().clone();
    let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    for (title_case, expected) in [(true, "Grand & Gravois"), (false, "GRAND & GRAVOIS")] {
        entry.names.title_case = title_case;
        let mut b = Builder::new(date).unwrap();
        b.add(&Source {
            entry: &entry,
            path: fixtures().join("quirks"),
        })
        .unwrap();
        let tables = b.finish("fixture", date).unwrap().0;
        let tt = tables.view();
        stop(&tt, expected);
    }
}

/// A trip-to-trip rule's stops are the timetable's stop numbers, not
/// the builder's.
#[test]
fn trip_rules_name_the_timetables_stops() {
    let tt = tt();
    let s6 = stop(&tt, "Quirk Station Rail");
    let (t3, t5) = (trips_of(&tt, "T3")[0], trips_of(&tt, "T5")[0]);
    let (g3, g5) = (tt.trips[t3 as usize].gtfs, tt.trips[t5 as usize].gtfs);
    let rule = tt.trip_rules.iter().find(|r| r.from == g3 && r.to == g5).expect("the T3 to T5 rule");
    assert_eq!((rule.from_stop, rule.to_stop), (s6, s6));
    assert!(tt.trip_rule_at(g3, g5, s6, s6).is_some());
    // The builder numbered S6 after the unused entrance and the stop at 0,0;
    // the timetable keeps only stops a route uses.
    assert!(
        tt.trip_rules
            .iter()
            .all(|r| [r.from_stop, r.to_stop].iter().all(|&s| s == tt::NONE || (s as usize) < tt.stops.len()))
    );
}

/// A feed whose calendar ended before the build date is left out, and
/// the region's validUntil is the least over the feeds actually built.
#[test]
fn ended_feed_left_out_of_valid_until() {
    let ledger = Ledger::read(&fixtures().join("feeds.json")).unwrap();
    let quirks = ledger.feeds.iter().find(|f| f.id == "quirks").unwrap();
    let metro = ledger.feeds.iter().find(|f| f.id == "synthetic-metro").unwrap();
    // Quirks' calendar ends 8 November 2026; synthetic-metro runs through 2030-12-31.
    let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
    let mut b = Builder::new(date).unwrap();
    b.add(&Source {
        entry: quirks,
        path: fixtures().join("quirks"),
    })
    .unwrap();
    b.add(&Source {
        entry: metro,
        path: fixtures().join("synthetic-metro"),
    })
    .unwrap();
    let (t, _) = b.finish("fixture", date).unwrap();
    let feeds: Vec<&str> = t.meta["feeds"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(feeds, ["synthetic-metro"]);
    assert_eq!(t.meta["validUntil"], "2030-12-31");
    assert_eq!(t.meta["leftOut"][0]["id"], "quirks");
    assert_eq!(t.meta["leftOut"][0]["validTo"], "2026-11-08");
    assert!(!t.trips.is_empty());
}

/// Keyed feeds name a key file on the server and one way to send the key,
/// never the key itself.
#[test]
fn keyed_feeds_name_a_key_file_and_one_way_to_send_it() {
    let ledger: serde_json::Value = serde_json::from_slice(&std::fs::read(fixtures().join("feeds.json")).unwrap()).unwrap();
    let path = std::env::temp_dir().join(format!("sidewinder-keyed-ledger-{}.json", std::process::id()));
    let with = |key: serde_json::Value| {
        let mut l = ledger.clone();
        l["feeds"][0]["key"] = key;
        l["feeds"][0]["gzip"] = serde_json::json!(true);
        std::fs::write(&path, serde_json::to_vec(&l).unwrap()).unwrap();
        Ledger::read(&path)
    };
    let header = with(serde_json::json!({"file": "wmata", "header": "api_key"})).unwrap();
    assert_eq!(header.feeds[0].key.as_ref().unwrap().header.as_deref(), Some("api_key"));
    assert!(header.feeds[0].gzip);
    assert!(with(serde_json::json!({"file": "511", "query": "api_key"})).is_ok());
    assert!(with(serde_json::json!({"file": "511", "query": "api_key", "redirect_hosts": ["cdn.example"]})).is_ok());
    for bad in [
        serde_json::json!({"file": "wmata"}),
        serde_json::json!({"file": "wmata", "header": "a", "query": "b"}),
        serde_json::json!({"file": "../env", "query": "key"}),
        serde_json::json!({"file": "x", "query": "key", "value": "secret"}),
        serde_json::json!({"file": "x", "query": "key", "redirect_hosts": ["https://cdn.example"]}),
        serde_json::json!({"file": "x", "query": "key", "redirect_hosts": [""]}),
        serde_json::json!("WMATA_KEY"),
    ] {
        assert!(with(bad.clone()).is_err(), "{bad}");
    }
    std::fs::remove_file(&path).unwrap();
}

/// A credit's link: https only, a host, no credentials or spaces, at most 200 characters.
#[test]
fn credit_links_are_plain_https() {
    use sidewinder_transit::ledger::credit_link;
    assert!(credit_link("https://511.org"));
    assert!(credit_link("https://www.belgianmobility.io/en/terms.html?x=1#y"));
    for bad in [
        "http://511.org",
        "https://",
        "https://user:pass@511.org/",
        "https://511.org/a b",
        "https://511.org/\n",
        "javascript:alert(1)",
        "511.org",
        format!("https://511.org/{}", "a".repeat(190)).as_str(),
    ] {
        assert!(!credit_link(bad), "{bad}");
    }
    let ledger: serde_json::Value = serde_json::from_slice(&std::fs::read(fixtures().join("feeds.json")).unwrap()).unwrap();
    let path = std::env::temp_dir().join(format!("sidewinder-link-ledger-{}.json", std::process::id()));
    let mut l = ledger.clone();
    l["feeds"][0]["licence"]["link"] = serde_json::json!("http://511.org");
    std::fs::write(&path, serde_json::to_vec(&l).unwrap()).unwrap();
    assert!(Ledger::read(&path).is_err());
    std::fs::remove_file(&path).unwrap();
    let fixture = Ledger::read(&fixtures().join("feeds.json")).unwrap();
    let metro = fixture.feeds.iter().find(|f| f.id == "synthetic-metro").unwrap();
    assert_eq!(metro.credit_url(), Some("https://example.org/synthetic-metro"));
    // No link and a licence page that isn't https: no link.
    let quirks = fixture.feeds.iter().find(|f| f.id == "quirks").unwrap();
    assert_eq!(quirks.credit_url(), None);
}

#[test]
fn plain_local_gtfs_builds_without_a_ledger_for_zip_and_directory() {
    use std::io::Write;
    let src_dir = fixtures().join("synthetic-metro");
    // Build directly from the directory on today's date (no ledger, no fixed date required).
    let today = chrono::DateTime::from_timestamp(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64, 0)
        .unwrap()
        .date_naive();
    let from_dir = sidewinder_transit::build::from_gtfs(std::slice::from_ref(&src_dir), "local", None, today).unwrap();
    assert!(!from_dir.stops.is_empty());
    assert!(!from_dir.routes.is_empty());
    assert!(!from_dir.trips.is_empty());
    assert_eq!(from_dir.meta["feeds"][0]["id"], "synthetic-metro");
    assert_eq!(from_dir.meta["feeds"][0]["name"], "Synthetic Metro");
    assert_eq!(from_dir.meta["feeds"][0]["credit"], "Synthetic Metro");
    assert!(from_dir.meta["feeds"][0]["clients"].is_null());

    // Zip the synthetic-metro fixture and build directly from the .zip archive too.
    let zip_path = std::env::temp_dir().join(format!("synthetic-metro-{}.zip", std::process::id()));
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for entry in std::fs::read_dir(&src_dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            zw.start_file(name.to_string_lossy(), opts).unwrap();
            zw.write_all(&std::fs::read(entry.path()).unwrap()).unwrap();
        }
        zw.finish().unwrap();
    }
    let from_zip = sidewinder_transit::build::from_gtfs(&[zip_path.clone(), src_dir.clone()], "local", None, today).unwrap();
    assert_eq!(from_zip.meta["feeds"].as_array().unwrap().len(), 2);
    assert_eq!(from_zip.trips.len(), from_dir.trips.len() * 2);
    std::fs::remove_file(&zip_path).unwrap();
}

#[test]
fn service_provenance_roundtrips_without_changing_ordinary_arrays() {
    let t = built();
    for (i, p) in t.provenance.iter().enumerate() {
        let trip = &t.trips[i];
        let zone: chrono_tz::Tz = t.meta["timeZones"][p.zone as usize].as_str().unwrap().parse().unwrap();
        for d in 0..tt::DAYS {
            if p.dates[d / 64] & (1 << (d % 64)) == 0 {
                continue;
            }
            let date = chrono::DateTime::from_timestamp(t.view().t0, 0).unwrap().date_naive() + chrono::Days::new(d as u64);
            let abs = sidewinder_transit::build::day_origin(zone, date) + i64::from(p.start) - t.view().t0;
            assert_eq!(abs.rem_euclid(86400) as u32, trip.first_dep);
            let day = abs.div_euclid(86400) as usize;
            assert_ne!(t.day_sets[trip.days as usize][day / 64] & (1 << (day % 64)), 0);
        }
    }
    for i in trips_of(&t.view(), "T10") {
        assert_eq!(t.provenance[i as usize].timing, 2);
    }
    let path = std::env::temp_dir().join(format!("provenance-size-{}.transit", std::process::id()));
    let after = t.write(&path).unwrap();
    let mut old = t.clone();
    old.provenance.clear();
    let before = old.write(&path).unwrap();
    println!("quirks provenance bytes before={before} after={after} trips={}", t.trips.len());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_reused_search_answers_as_a_fresh_one_in_either_direction() {
    let tt = tt();
    let n = tt.stops.len() as u32;
    let times = [at(&tt, 2026, 11, 2, 6, 0), at(&tt, 2026, 11, 2, 8, 30), at(&tt, 2026, 11, 2, 23, 0)];
    // Several ends, one named twice (the least seconds counts), so a stale
    // end or ride left by one search would show in the next.
    let ends = |s: u32| [(s, 300), ((s + 1) % n, 60), (s, 120)];
    let mut reused = Raptor::new(&tt, 7);
    let mut answered = 0;
    for from in 0..n {
        for to in (0..n).filter(|&to| to != from) {
            for &time in &times {
                let (access, egress) = (ends(from), ends(to));
                let q = |time: i64, horizon: i64| Query {
                    access: &access,
                    egress: &egress,
                    time,
                    horizon,
                    rides: 7,
                    route_ok: &|_| true,
                    trip_ok: &|_, _, _, _| true,
                };
                let legs = |js: Vec<sidewinder_transit::raptor::Journey>| js.into_iter().map(|j| j.legs).collect::<Vec<_>>();
                let first = |c: u32, _: i64, _: usize, _: u32| c.is_multiple_of(2);
                let forward = q(time, time + 6 * 3600);
                let backward = q(time, time - 6 * 3600);
                let fresh = || Raptor::new(&tt, 7);
                let want = (
                    legs(fresh().forward(&tt, &forward)),
                    legs(fresh().backward(&tt, &backward)),
                    legs(fresh().backward_first(&tt, &backward, &first)),
                );
                let got = (
                    legs(reused.forward(&tt, &forward)),
                    legs(reused.backward(&tt, &backward)),
                    legs(reused.backward_first(&tt, &backward, &first)),
                );
                assert_eq!(got, want, "from {from} to {to} at {time}");
                answered += usize::from(!want.0.is_empty()) + usize::from(!want.1.is_empty());
            }
        }
    }
    assert!(answered > 0);
}
