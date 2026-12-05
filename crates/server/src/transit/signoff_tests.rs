use super::trip::{choose_final, merge_ride};
use super::*;
#[test]
fn share_ends_choose_walk_on_ties_and_keep_labels_in_both_directions() {
    use sidewinder_transit::tt::{StopRec, Tables};
    let app = crate::journey::tests::fixture();
    let map = &app.maps[0];
    let mut tables = Tables {
        stations: vec![Default::default()],
        stops: [10000, 150000, 310000].into_iter().map(|lon| StopRec { lon, ..Default::default() }).collect(),
        link_foot: vec![Default::default(); 3],
        link_bike: vec![Default::default(); 3],
        stop_change: vec![0; 3],
        stop_routes_at: vec![0; 4],
        ..Default::default()
    };
    link::link(&mut tables, map.g, &HashMap::new(), &HashMap::new()).unwrap();
    let tables = Box::leak(Box::new(tables));
    let tr = Transit {
        tt: tables.view(),
        rules: vec![],
        public_routes: vec![],
        zones: vec![],
        grid: HashMap::from([((0, 0), vec![0, 1, 2])]),
        raptors: Mutex::new(vec![]),
        coverage: Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, &[]),
        path: PathBuf::new(),
    };
    let body = json!({"from":[0.001,0],"to":[0.031,0],"modes":["transit","share"],"sides":false});
    let share = app
        .transit_share_ends::<false>(map, &tr, &crate::journey::read(body.clone(), None).unwrap(), &SearchControl::request())
        .unwrap();
    let mut transit: TransitBody = crate::street::read(json!({"from":[0.001,0],"to":[0.031,0],"sides":false})).unwrap();
    transit.bike = crate::journey::read(body.clone(), None).unwrap().bike_choice();
    for forward in [true, false] {
        let stop = if forward { 2 } else { 0 };
        let mut ends = Ends {
            stops: vec![(stop, 3000), (1, 0)],
            links: HashMap::new(),
            settled: 0,
            shares: HashMap::new(),
        };
        share.merge(&mut ends, forward, 0.0);
        assert!(!ends.shares.contains_key(&1));
        let path = &ends.shares[&stop];
        let way = app.transit_share_way(&transit, path, &SearchControl::request()).unwrap();
        let legs = way.leg.as_array().unwrap();
        assert_eq!(legs.iter().map(|l| l["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["walk", "bike", "walk"]);
        assert_ne!(legs[1]["from"]["dock"]["id"], legs[1]["to"]["dock"]["id"]);
        assert!(way.seconds < 3000.0);
        // Reuse the exact rounded share time, including boarding buffer.
        let buffer = if forward { 60.0 } else { 0.0 };
        let tied = ends.stops.iter().find(|s| s.0 == stop).unwrap().1 + buffer as u32;
        ends.stops = vec![(stop, tied)];
        ends.shares.clear();
        ends.links.clear();
        share.merge(&mut ends, forward, buffer);
        assert_eq!(ends.stops.iter().find(|s| s.0 == stop).unwrap().1, tied);
        assert!(!ends.shares.contains_key(&stop), "exact tie must keep walking");
        assert!(!ends.links.contains_key(&stop));
    }
    let public = app
        .transit_share_ends::<true>(map, &tr, &crate::journey::read(body, None).unwrap(), &SearchControl::request())
        .unwrap();
    let mut engine = json!({"transit":{"legsMs":0}});
    let mut credits = vec![];
    public.finish(&[], &mut credits, &mut engine, 0.0);
    assert!(!engine.to_string().contains("held"));
    assert!(!credits.iter().any(|c| c["source"].as_str().unwrap().starts_with("share:")));
    assert!(!credits.iter().any(|c| c["source"] == "copernicus-dem"));
}
#[test]
fn notices_are_optional_and_dates_reach_sources() {
    let f = json!({"id":"metra", "notice":"Required credit", "updatedAt":"2026-11-01T06:00:00Z"});
    assert_eq!(with_extras(&f, json!({}))["notice"], "Required credit");
    assert!(with_extras(&json!({}), json!({})).get("notice").is_none());
    // The download address ("url" in the timetable) never becomes the credit's link.
    let linked = json!({"url": "https://agency.example/gtfs.zip", "creditUrl": "https://511.org"});
    assert_eq!(with_extras(&linked, json!({}))["url"], "https://511.org");
    assert!(with_extras(&json!({"url": "https://agency.example/gtfs.zip"}), json!({})).get("url").is_none());
    let t = Box::leak(Box::new(sidewinder_transit::tt::Tables {
        meta: json!({"feeds":[f]}),
        ..Default::default()
    }));
    let tr = Transit {
        tt: t.view(),
        public_routes: vec![],
        rules: vec![],
        zones: vec![],
        grid: HashMap::new(),
        raptors: Mutex::new(vec![]),
        coverage: Coverage::from_rows(sidewinder_core::coverage::CELL_DEG, &[]),
        path: PathBuf::new(),
    };
    assert_eq!(tr.sources::<false>()["feeds"][0]["updatedAt"], "2026-11-01T06:00:00Z");
    assert_eq!(tr.sources::<false>()["feeds"][0]["notice"], "Required credit");
}
#[test]
fn known_accessibility_wins_before_final_deduplication() {
    let option = |status| json!({"legs":[{"kind":"train", "stepFree":status}]});
    let all = vec![(120, 600, 1, option("unknown")), (120, 600, 1, option("yes"))];
    assert_eq!(choose_final(all.clone(), 1, false, true)[0]["legs"][0]["stepFree"], "yes");
    assert_eq!(choose_final(all, 1, false, false)[0]["legs"][0]["stepFree"], "unknown");
    let mut prev = option("yes")["legs"][0].clone();
    merge_ride(&mut prev, option("unknown")["legs"][0].clone());
    assert_eq!(prev["stepFree"], "unknown");
}
