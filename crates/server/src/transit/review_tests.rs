use super::*;
#[test]
fn public_board_names_only_stops_with_allowed_routes() {
    use sidewinder_transit::tt::StationRec;
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let g = Box::leak(Box::new(
        sidewinder_build::build(
            sidewinder_build::osm::Extract::read(&fixtures.join("tower-grove.osm.pbf"), &std::env::temp_dir()).unwrap(),
            None,
        )
        .unwrap()
        .0,
    ));
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
    let mut t = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures.join("transit"),
        g,
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    let held = t.meta["feeds"].as_array().unwrap().iter().position(|f| f["id"] == "quirks").unwrap() as u16;
    let tt = t.view();
    let held_name = tt.stops.iter().find(|s| s.feed == held).unwrap().name;
    let allowed_name = tt.stops.iter().find(|s| s.feed != held && s.name != held_name).unwrap().name;
    let expected_held = tt.str(held_name).to_owned();
    let expected_allowed = tt.str(allowed_name).to_owned();
    t.stations = vec![
        StationRec {
            // Simulate a shared station labelled from a held feed.
            name: held_name,
            ..Default::default()
        },
        StationRec {
            name: held_name,
            ..Default::default()
        },
    ];
    let at = [-90.2436, 38.5960];
    for s in &mut t.stops {
        s.station = u32::from(s.feed == held);
        s.name = if s.feed == held { held_name } else { allowed_name };
        s.lon = ((at[0] + if s.feed == held { 0.0 } else { 0.001 }) * 1e7) as i32;
        s.lat = (at[1] * 1e7) as i32;
    }
    for l in &mut t.lines {
        l.mode = if l.feed == held { bikes::RAIL } else { bikes::BUS };
    }
    t.meta["feeds"][held as usize]["clients"] = json!("internal");
    let path = std::env::temp_dir().join(format!("board-name-{}.transit", std::process::id()));
    t.write(&path).unwrap();
    let mut tr = Transit::load(&path, g).unwrap();
    // A closer held train stop must not name an allowed bus board.
    let app = App::of(Map::new(g).with_transit(tr));
    let time = Some("2026-11-02T07:00:00-06:00");
    let internal = app.transit_board_for::<false>(at, time, 400.0).unwrap();
    assert_eq!(internal["name"], expected_held);
    let public = app.transit_board_for::<true>(at, time, 400.0).unwrap();
    assert_eq!(public["name"], expected_allowed);
    assert!(!public["lines"].as_array().unwrap().is_empty());
    tr = Transit::load(&path, g).unwrap();
    tr.public_routes.fill(false);
    let app = App::of(Map::new(g).with_transit(tr));
    assert_eq!(
        app.transit_board_for::<true>(at, time, 400.0).unwrap(),
        json!({"name":"", "lines":[], "attribution":[]})
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn held_entrances_link_only_their_own_feed_at_shared_stations() {
    use sidewinder_transit::tt::{LinkRec, StationRec, StopRec, Tables};
    let mut n = crate::support::Network::new(&[[0, 0], [10000, 0]]);
    n.edge(0, 1);
    let g = n.build();
    let mut t = Tables {
        meta: json!({"feeds":[{"id":"open", "clients":null}, {"id":"held", "clients":null}]}),
        stops: (0..2)
            .map(|feed| StopRec {
                lon: 5000,
                lat: 20000,
                feed,
                ..Default::default()
            })
            .collect(),
        stations: vec![StationRec::default()],
        stop_routes_at: vec![0; 3],
        stop_change: vec![0; 2],
        link_foot: vec![LinkRec::default(); 2],
        link_bike: vec![LinkRec::default(); 2],
        ..Default::default()
    };
    let entrances = HashMap::from([("held/station".to_string(), vec![[0.0, 0.0]])]);
    let before = link::link(&mut t, &g, &HashMap::new(), &entrances).unwrap();
    assert_eq!(before["foot"]["entrance"], 2);
    assert_eq!(before["bike"]["entrance"], 2);
    let original = t.clone();
    let key = |l: &LinkRec| (l.edge, l.seg, l.t.to_bits(), l.extra, l.dist);
    for clients in [Some(json!("internal")), Some(json!("unknown")), None] {
        t = original.clone();
        match clients {
            Some(v) => t.meta["feeds"][1]["clients"] = v,
            None => {
                t.meta["feeds"][1].as_object_mut().unwrap().remove("clients");
            }
        }
        let after = link::link(&mut t, &g, &HashMap::new(), &entrances).unwrap();
        for mode in ["foot", "bike"] {
            assert_eq!(after[mode]["entrance"], 1);
            assert_eq!(after[mode]["far"], 1);
        }
        for (old, new) in [(&original.link_foot, &t.link_foot), (&original.link_bike, &t.link_bike)] {
            assert_ne!(key(&old[0]), key(&new[0]), "open stop must lose the held entrance");
            assert_ne!(old[0].t, new[0].t, "the access path must meet the street elsewhere");
            assert_ne!(old[0].extra, new[0].extra, "the access walk must be recomputed");
            assert_eq!(key(&old[1]), key(&new[1]), "held stop keeps its own entrance");
            assert!(new[0].dist > 100);
            assert_eq!(new[1].dist, 0);
        }
    }
}

#[test]
fn unicode_headsigns_preserve_the_destination_without_byte_offsets_from_case_folding() {
    assert_eq!(toward("İ Line to École"), "École");
    assert_eq!(toward("To İstasyon"), "İstasyon");
    for c in ["İ", "é", "中", "🚲", "\u{0307}"] {
        for s in [format!("{c} to {c}"), format!("TO {c}"), format!("{c}{c}")] {
            assert!(!toward(&s).is_empty());
        }
    }
}
#[test]
fn fixture_footpaths_draw_on_their_stored_network_links() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let g = Box::leak(Box::new(
        sidewinder_build::build(
            sidewinder_build::osm::Extract::read(&fixtures.join("tower-grove.osm.pbf"), &std::env::temp_dir()).unwrap(),
            None,
        )
        .unwrap()
        .0,
    ));
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
    let mut tables = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures.join("transit"),
        g,
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    let app = App::of(Map::new(g));
    let map = &app.maps[0];
    let tt = tables.view();
    let mut drawn = 0;
    for from in 0..tt.stops.len() as u32 {
        for &[to, _] in &tt.foot_out[tt.foot_out_at[from as usize] as usize..tt.foot_out_at[from as usize + 1] as usize] {
            let leg = app
                .transit_transfer(map, &tt, from, to, &SearchControl::default())
                .unwrap_or_else(|| panic!("footpath {from} -> {to} cannot be drawn"));
            assert!(leg["geometry"]["coordinates"].as_array().is_some_and(|c| !c.is_empty()));
            assert!(leg.get("straight").is_none());
            let k = tt.foot_kind[tt.foot_out_at[from as usize] as usize + tt.foot_out(from).iter().position(|p| p[0] == to).unwrap()];
            if k != 0 {
                assert_eq!(leg["within"], if k == 1 { "station" } else { "street" });
                assert_eq!(leg["geometry"]["coordinates"], json!([round_point(tt.coord(from)), round_point(tt.coord(to))]));
                assert_eq!(leg["steps"], json!([]));
                assert_eq!(leg["distance"], graph::haversine(tt.coord(from), tt.coord(to)));
            } else {
                assert!(leg.get("within").is_none());
            }
            drawn += 1;
        }
    }
    assert!(drawn > 100, "exercise distinct stops and streets");
    tables.foot_kind.fill(0);
    tables.link_foot[0] = Default::default();
    assert!(app.transit_transfer(map, &tables.view(), 0, 1, &SearchControl::default()).is_none());
}
#[test]
fn unlinked_transfers_only_cross_a_station_or_short_street() {
    use sidewinder_transit::tt::{StationRec, StopRec, Tables};
    let n = crate::support::Network::new(&[[0, 0], [1000, 0]]);
    let g = n.build();
    let mut t = Tables {
        stops: vec![
            StopRec {
                lon: 100000,
                station: 0,
                ..Default::default()
            },
            StopRec {
                lon: 130000,
                station: 0,
                ..Default::default()
            },
            StopRec {
                lon: 102000,
                station: 1,
                ..Default::default()
            },
            StopRec {
                lon: 120000,
                station: 2,
                ..Default::default()
            },
        ],
        stations: vec![StationRec::default(); 3],
        stop_routes_at: vec![0; 5],
        link_foot: vec![Default::default(); 4],
        link_bike: vec![Default::default(); 4],
        stop_change: vec![0; 4],
        meta: json!({}),
        ..Default::default()
    };
    link::link(&mut t, &g, &Default::default(), &Default::default()).unwrap();
    assert!(t.link_foot.iter().all(|l| !l.linked()));
    let tt = t.view();
    let seconds = (graph::haversine(tt.coord(0), tt.coord(1)) * 1.5 / link::WALK_MPS).round() as u32;
    assert_eq!(tt.foot_out(0), &[[1, seconds], [2, 60]]);
    assert_eq!(&tt.foot_kind[..2], &[1, 2]);
    assert!(!tt.foot_in(3).iter().any(|p| p[0] == 0));
    let app = App::of(Map::new(Box::leak(Box::new(g))));
    for (to, within) in [(1, "station"), (2, "street")] {
        let leg = app.transit_transfer(&app.maps[0], &tt, 0, to, &SearchControl::default()).unwrap();
        assert_eq!(leg["within"], within);
        assert_eq!(leg["steps"], json!([]));
        assert_eq!(leg["duration"], tt.foot_out(0)[to as usize - 1][1]);
    }
    assert!(app.transit_transfer(&app.maps[0], &tt, 0, 3, &SearchControl::default()).is_none());
}
#[test]
fn island_stop_keeps_main_links_and_routes_access_and_egress_for_both_profiles() {
    use sidewinder_transit::tt::{StationRec, StopRec, Tables};
    // The island meets the real endpoint snap threshold (200), but
    // stays below one percent of the main network.
    let mut n = crate::support::Network::new(&[[0, 0], [20000, 0], [0, 5000], [20000, 5000]]);
    for _ in 0..200 {
        n.edge(0, 1);
    }
    n.edge(2, 3);
    let mut previous = 3;
    for i in 0..20000 {
        let next = n.nodes.len() as u32;
        n.nodes.push([20100 + i * 100, 5000]);
        n.flags.push(0);
        n.edge(previous, next);
        previous = next;
    }
    let g = Box::leak(Box::new(n.build()));
    let mut t = Tables {
        stops: vec![StopRec {
            lon: 18000,
            lat: 0,
            ..Default::default()
        }],
        stations: vec![StationRec::default()],
        stop_routes_at: vec![0, 0],
        stop_change: vec![0],
        link_foot: vec![Default::default()],
        link_bike: vec![Default::default()],
        ..Default::default()
    };
    link::link(&mut t, g, &HashMap::new(), &HashMap::new()).unwrap();
    assert!(t.link_foot[0].edge >= 200);
    assert!(t.link_bike[0].edge >= 200);
    assert!(t.local_foot[0].edge < 200);
    assert!(t.local_bike[0].edge < 200);
    assert!(t.foot_out.is_empty());
    let t = Box::leak(Box::new(t));
    let tr = Transit::test_stub(t.view(), HashMap::from([((0, 0), vec![0])]));
    let app = App::of(Map::new(g));
    let map = &app.maps[0];
    for mode in ["walk", "bike"] {
        let m = app.metric(mode, "direct");
        let ctl = SearchControl::default();
        let ctx = TransitEndsCtx {
            map,
            tr: &tr,
            m: &m,
            control: &ctl,
        };
        for (at, island) in [([0.0002, 0.0], true), ([0.0002, 0.0005], false)] {
            for forward in [true, false] {
                let ends = app
                    .transit_ends(
                        &ctx,
                        at,
                        TransitEndsWalk {
                            forward,
                            limit: 1200.0,
                            pace: 1.4,
                            nominal: 1.4,
                            buffer: 60.0,
                        },
                    )
                    .unwrap();
                assert_eq!(ends.stops.len(), 1);
                let l = ends.links[&0];
                assert_eq!(l.edge < 200, island);
                assert!(ends.stops[0].1 > 60);
                let target = link::snap_of(g, &l);
                let src = map.snap_point(&m, at).unwrap();
                let (a, b) = if forward { (&src, &target) } else { (&target, &src) };
                let route = sidewinder_core::search::Search::new(g).route(g, &m, a, b).unwrap();
                assert!(route.weight > 0.0);
                let body: TransitBody = crate::street::read(json!({"from": at, "to": target.point})).unwrap();
                let (from, to) = if forward { (at, target.point) } else { (target.point, at) };
                let street = crate::street::resolve(mode, "direct", None, Default::default(), crate::street::Endpoint::Route, None).unwrap();
                let prefs = body.street_preferences();
                let way = app
                    .transit_way(
                        &TransitWayAsk {
                            prefs: &prefs,
                            street: &street,
                            kind: "walk",
                            pace: 1.4,
                            nominal: 1.4,
                            control: &ctl,
                        },
                        from,
                        to,
                        ("Start", "Stop"),
                    )
                    .unwrap();
                assert!(way.seconds > 0.0);
                assert!(way.leg["geometry"]["coordinates"].as_array().unwrap().len() >= 2);
            }
        }
    }
}
#[test]
fn a_snapped_point_without_reachable_stops_does_not_get_a_straight_way() {
    use sidewinder_transit::tt::{LinkRec, StopRec, Tables};
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let g = Box::leak(Box::new(
        sidewinder_build::build(
            sidewinder_build::osm::Extract::read(&fixtures.join("tower-grove.osm.pbf"), &std::env::temp_dir()).unwrap(),
            None,
        )
        .unwrap()
        .0,
    ));
    let app = App::of(Map::new(g));
    let map = &app.maps[0];
    let m = app.metric("walk", "chill");
    let at = [-90.2436, 38.5960];
    assert!(map.snap_point(&m, at).is_ok());
    let tables = Box::leak(Box::new(Tables {
        stops: vec![StopRec {
            lon: -902436000,
            lat: 385970000,
            ..Default::default()
        }],
        link_foot: vec![LinkRec::default()],
        link_bike: vec![LinkRec::default()],
        ..Default::default()
    }));
    let p = tables.view().coord(0);
    let tr = Transit::test_stub(
        tables.view(),
        HashMap::from([(((p[1] / CELL).floor() as i32, (p[0] / CELL).floor() as i32), vec![0])]),
    );
    let ctl = SearchControl::default();
    let ctx = TransitEndsCtx {
        map,
        tr: &tr,
        m: &m,
        control: &ctl,
    };
    let walk = TransitEndsWalk {
        forward: true,
        limit: 1200.0,
        pace: 1.4,
        nominal: 1.4,
        buffer: 60.0,
    };
    let ends = app.transit_ends(&ctx, at, walk).unwrap();
    assert!(ends.stops.is_empty());
    let ends = app.transit_ends(&ctx, [-90.2436, 38.75], walk).unwrap_err();
    assert_eq!(ends.code, "not_near");
    assert_eq!(ends.message, crate::NOT_NEAR);
}

#[test]
fn last_departure_endpoint_does_not_claim_morning_service_after_overnight_gap() {
    use chrono::NaiveDate;
    use sidewinder_transit::build::day_origin;
    use sidewinder_transit::tt::{ALIGHT, BOARD, LineRec, LinkRec, NONE, Provenance, RouteRec, StationRec, StopRec, Tables, TripRec};

    let mut n = crate::support::Network::new(&[[0, 0], [10_000, 0], [20_000, 0]]);
    for _ in 0..200 {
        n.edge(0, 1);
    }
    n.edge(1, 2);
    let g = Box::leak(Box::new(n.build()));
    let day = NaiveDate::from_ymd_opt(2026, 11, 6).unwrap();
    let zone = chrono_tz::America::Chicago;
    let t0 = (day - chrono::Days::new(1)).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();

    let mut t = Tables {
        meta: json!({
            "format": sidewinder_transit::tt::FORMAT,
            "t0": t0,
            "timeZones": [zone.name()],
            "bikeRules": [{"default": "yes", "rules": []}],
            "feeds": [{
                "id": "city",
                "name": "City Transit",
                "credit": "Schedules from City Transit",
                "licence": {"kind": "cc0"},
                "clients": null,
                "validFrom": "2026-11-05",
                "validTo": "2026-11-12",
            }],
        }),
        stops: vec![
            StopRec {
                lon: 1000,
                lat: 0,
                station: 0,
                ..Default::default()
            },
            StopRec {
                lon: 19_000,
                lat: 0,
                station: 1,
                ..Default::default()
            },
        ],
        stations: vec![StationRec::default(); 2],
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

    // Late-night service ends at 00:45 (24:45 on `day`); next morning starts at
    // 04:15 and 05:51 on `day + 1`.
    let departures = [(0i64, 23 * 3600u32), (0, 24 * 3600 + 45 * 60), (1, 4 * 3600 + 15 * 60), (1, 5 * 3600 + 51 * 60)];
    let mut rows: Vec<_> = departures
        .iter()
        .map(|&(offset, start)| {
            let d = day + chrono::Duration::days(offset);
            let abs = day_origin(zone, d) + i64::from(start) - t0;
            let utcday = abs.div_euclid(86400);
            let mut days = [0u64; 2];
            days[utcday as usize / 64] |= 1 << (utcday % 64);
            let mut dates = [0u64; 2];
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
    let mut union = [0u64; 2];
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
    link::link(&mut t, g, &HashMap::new(), &HashMap::new()).unwrap();
    t.coverage = sidewinder_core::coverage::cells(&[[1000, 0], [19_000, 0]]).1;
    let path = std::env::temp_dir().join(format!("last-gap-server-{}.transit", std::process::id()));
    t.write(&path).unwrap();
    let tr = Transit::load(&path, g).unwrap();
    let app = App::of(Map::new(g).with_transit(tr)).with_transit();
    let body = LastDepartureBody {
        from: vec![0.0001, 0.0],
        to: vec![0.0019, 0.0],
        service_day: "2026-11-06".into(),
    };
    let ans = app.last_departure::<false>(&body, &SearchControl::request()).unwrap();
    assert_eq!(ans["status"], "lastDeparture", "{ans}");
    let dep = plan::parse_iso(ans["departure"].as_str().unwrap()).unwrap();
    let expected_board = day_origin(zone, day) + 24 * 3600 + 45 * 60;
    // Departure is shortly before the 00:45 boarding (access walk + 60s buffer),
    // never the 04:15 or 05:51 morning trips.
    assert!(dep <= expected_board && dep >= expected_board - 300, "unexpected departure {ans}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn zero_distance_routed_transfer_emits_empty_steps_without_dummy_turns() {
    use sidewinder_transit::tt::{LinkRec, StationRec, StopRec, Tables};
    let mut n = crate::support::Network::new(&[[0, 0], [10_000, 0]]);
    n.edge(0, 1);
    let g = Box::leak(Box::new(n.build()));
    let mut t = Tables {
        stops: vec![
            StopRec {
                lon: 5000,
                lat: 1000,
                ..Default::default()
            },
            StopRec {
                lon: 5000,
                lat: -1000,
                ..Default::default()
            },
        ],
        stations: vec![StationRec::default()],
        stop_routes_at: vec![0; 3],
        stop_change: vec![60; 2],
        link_foot: vec![LinkRec::default(); 2],
        link_bike: vec![LinkRec::default(); 2],
        ..Default::default()
    };
    link::link(&mut t, g, &HashMap::new(), &HashMap::new()).unwrap();
    t.foot_out_at = vec![0, 1, 1];
    t.foot_out = vec![[1, 60]];
    t.foot_kind = vec![0];
    t.foot_in_at = vec![0, 0, 1];
    t.foot_in = vec![[0, 60]];
    let app = App::of(Map::new(g));
    let leg = app.transit_transfer(&app.maps[0], &t.view(), 0, 1, &SearchControl::request()).unwrap();
    assert_eq!(leg["kind"], "walk");
    assert!(leg.get("within").is_none());
    assert!(leg["distance"].as_f64().unwrap() > 10.0);
    assert_eq!(leg["duration"], 60);
    assert_eq!(leg["steps"], json!([]));
    let coords = leg["geometry"]["coordinates"].as_array().unwrap();
    assert_eq!(coords.len(), 2);
    assert_ne!(coords[0], coords[1]);
}

/// An answer without its timings, which are all that may differ between runs.
fn untimed(mut v: Value) -> Value {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(o) => {
                o.retain(|k, _| k != "ms" && !k.ends_with("Ms"));
                o.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut v);
    v
}

#[test]
fn trips_answer_the_same_with_idle_workers_helping_or_none() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let g = Box::leak(Box::new(
        sidewinder_build::build(
            sidewinder_build::osm::Extract::read(&fixtures.join("tower-grove.osm.pbf"), &std::env::temp_dir()).unwrap(),
            None,
        )
        .unwrap()
        .0,
    ));
    let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
    let tables = sidewinder_transit::build::region(
        &ledger,
        "fixture",
        &fixtures.join("transit"),
        g,
        chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        false,
    )
    .unwrap();
    let path = std::env::temp_dir().join(format!("helpers-{}.transit", getrandom::u64().unwrap()));
    tables.write(&path).unwrap();
    let tr = Transit::load(&path, g).unwrap();
    std::fs::remove_file(&path).unwrap();
    let app = App::of(Map::new(g).with_transit(tr)).with_transit();
    let tt = &app.maps[0].transit.as_ref().unwrap().tt;
    let n = tt.stops.len() as u32;
    // A little off the stops, so both trees have streets to grow over.
    let near = |s: u32| {
        let p = tt.coord(s);
        [p[0] + 0.0012, p[1] - 0.0009]
    };
    let mut bodies = Vec::new();
    for (i, from) in (0..n).step_by(3).enumerate() {
        let to = (from * 7 + 5) % n;
        let mut b = json!({"from": near(from), "to": near(to)});
        b[if i % 2 == 0 { "departAt" } else { "arriveBy" }] = json!(format!("2026-11-02T{:02}:20:00-06:00", 7 + i % 3));
        if i % 3 == 2 {
            b["mode"] = json!("bike");
        }
        bodies.push(b);
    }
    let answers = |app: &App| -> Vec<Value> {
        bodies
            .iter()
            .map(|b| match app.transit(&crate::street::read(b.clone()).unwrap()) {
                Ok(v) => untimed(v),
                Err(p) => json!({"code": p.code}),
            })
            .collect()
    };
    let helped = answers(&app);
    let alone = {
        // Every worker busy: no helper can be had, and each tree grows in turn.
        let search = &app.admission.search;
        let _busy = search.clone().try_acquire_many_owned(search.available_permits() as u32).unwrap();
        assert!(app.admission.try_helper().is_none());
        answers(&app)
    };
    assert_eq!(helped, alone);
    assert!(helped.iter().filter(|v| v.get("options").is_some()).count() >= 3, "{helped:?}");
    assert_eq!(
        app.admission.search.available_permits(),
        app.admission.workers(),
        "helpers give their workers back"
    );
}
