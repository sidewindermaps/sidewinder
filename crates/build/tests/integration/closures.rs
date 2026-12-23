use sidewinder_build::{conditional::Date, tags};
use sidewinder_core::graph::{W_BIKE, W_FOOT, W2_CONDITIONAL, W3_CLOSED, W3_FOOTWAY};

fn access(t: &[(&str, &str)], date: &str) -> (bool, bool) {
    let w = tags::way_info_on(t, 1, Date::parse(date).unwrap(), &mut |_| 0).map(|x| x.0);
    (w.is_some_and(|w| w.has(W_BIKE)), w.is_some_and(|w| w.has(W_FOOT)))
}

#[test]
fn dated_access_respects_traveller_precedence_and_never_opens_alleycat() {
    let date = "2026-10-14";
    let no = "no @ (2026 Oct 01-2026 Dec 15)";
    let mut t = vec![("highway", "service"), ("access:conditional", no)];
    assert_eq!(access(&t, date), (false, false));
    t.push(("bicycle", "yes"));
    assert_eq!(access(&t, date), (true, false));
    t.push(("bicycle:conditional", no));
    assert_eq!(access(&t, date), (false, false));
    t.push(("foot", "yes"));
    assert_eq!(access(&t, date), (false, true));
    let info = tags::way_info_on(t.as_slice(), 1, Date::parse(date).unwrap(), &mut |_| 0).unwrap().0;
    assert!(info.has3(W3_CLOSED));
    assert!(info.has2(W2_CONDITIONAL));
    assert_eq!(access(&t, "2026-12-16"), (true, true));
    assert_eq!(access(&[("highway", "cycleway"), ("bicycle:conditional", no)], date), (false, true));
    // Closing a footway to bikes keeps what else the way is.
    let footway = [("highway", "footway"), ("bicycle", "yes"), ("bicycle:conditional", no)];
    let closed = tags::way_info_on(&footway[..], 1, Date::parse(date).unwrap(), &mut |_| 0).unwrap().0;
    assert!(closed.has3(W3_CLOSED) && closed.has3(W3_FOOTWAY));
    assert!(closed.has(W_FOOT) && !closed.has(W_BIKE));
    assert_eq!(access(&[("highway", "residential"), ("vehicle:conditional", no)], date), (false, true));
    assert_eq!(access(&[("highway", "residential"), ("foot:conditional", no)], date), (true, false));
    assert_eq!(access(&[("route", "ferry"), ("access:conditional", no)], date), (false, false));
    assert_eq!(
        access(&[("highway", "path"), ("access", "no"), ("bicycle:conditional", "yes @ Oct")], date),
        (true, false)
    );
    assert_eq!(
        access(&[("highway", "path"), ("access", "no"), ("bicycle:conditional", "yes @ Oct")], "2026-11-01"),
        (false, false)
    );
}

#[test]
fn mapped_examples_keep_partial_days_open_and_seasonal_dates_closed() {
    // Missouri: North Leonor K. Sullivan Boulevard, way 6409889.
    let quay = [("highway", "tertiary"), ("access:conditional", "no @ (Fr-Su 20:00-06:00)")];
    assert_eq!(access(&quay, "2026-10-16"), (true, true));
    // Missouri: Grant's Trail, way 263596079.
    assert_eq!(
        access(
            &[
                ("highway", "cycleway"),
                ("bicycle", "permissive"),
                ("bicycle:conditional", "yes@(yield to pedestrians)")
            ],
            "2026-10-14"
        ),
        (true, true)
    );
    // California: Kings Canyon Scenic Sidewinder, way 10337920.
    let canyon = [("highway", "secondary"), ("access:conditional", "no @ (Nov 15-Apr 30)")];
    assert_eq!(access(&canyon, "2026-11-15"), (false, false));
    assert_eq!(access(&canyon, "2027-04-30"), (false, false));
    assert_eq!(access(&canyon, "2027-05-01"), (true, true));
    // California: Rhymes Road, way 10362569.
    let rhymes = [("highway", "track"), ("access:conditional", "no @ Jan 1 - Apr 14")];
    assert_eq!(access(&rhymes, "2026-04-14"), (false, false));
    assert_eq!(access(&rhymes, "2026-04-15"), (true, true));
    // California: Essex Street, way 6049152. Work narrows an open road.
    assert_eq!(access(&[("highway", "residential"), ("construction", "minor")], "2026-10-14"), (true, true));
    for hw in ["construction", "proposed"] {
        assert_eq!(
            access(&[("highway", hw), ("bicycle", "yes"), ("foot", "yes"), ("sidewalk", "both")], "2026-10-14"),
            (false, false)
        );
    }
}

#[test]
fn the_built_network_routes_each_traveller_around_their_closure() {
    use sidewinder_build::osm::Extract;
    use sidewinder_core::{
        cost::{Metric, Params},
        search::{Search, Snap},
    };
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/closures.osm.pbf");
    for (date, closed) in [("2026-10-14", true), ("2026-12-16", false)] {
        let ex = Extract::read_on(&path, &std::env::temp_dir(), Date::parse(date).unwrap()).unwrap();
        let g = sidewinder_build::build(ex, None).unwrap().0;
        let snap = |id| {
            let edge = (0..g.n_edges()).find(|&e| g.way_cold(g.edge_way(e)).osm_id() == id).unwrap() as u32;
            Snap {
                edge,
                frac: 0.5,
                point: g.coord(g.edge_from(edge as usize)),
                seg: 0,
                dist_m: 0.0,
                original: None,
                dir: None,
            }
        };
        for model in ["safer", "direct", "explore", "scofflaw", "walk-direct"] {
            let m = Metric::cached(&g, Params::builtin(model, None).unwrap());
            let route = Search::new(&g).route(&g, &m, &snap(10), &snap(30)).unwrap();
            let uses_closed = route.des.iter().any(|&de| g.way_of(de).osm_id == 20);
            assert_eq!(uses_closed, !closed || model == "walk-direct", "{date} {model}");
        }
    }
}
