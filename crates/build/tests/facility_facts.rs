//! Attached facilities through the PBF reader, country rules, build and costs.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, FacilityFacts, Graph},
};

fn line(tags: &[(&str, &str)], london: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    let (x, y) = if london { (-0.12, 51.5) } else { (13.4, 52.5) };
    p.node(1, x, y, &[]);
    p.node(2, x + 0.001, y, &[]);
    let mut all = vec![("highway", "residential")];
    all.extend_from_slice(tags);
    p.way(20, &[1, 2], &all);
    let f = pbf::File::new(&p.blocks());
    let ex = Extract::read_on(&f.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}
fn params(model: &str, cargo: bool) -> Params {
    let mut p = Params::builtin(model, None).unwrap();
    p.cargo = cargo;
    p
}

#[test]
fn side_both_plain_precedence_and_partial_facts() {
    for (key, value, surface, smoothness, width, speed) in [
        ("surface", "sett", "sett", 2, 30, 12.0),
        ("smoothness", "bad", "asphalt", 4, 30, 12.6),
        ("width", "1.5", "asphalt", 2, 15, 18.0),
    ] {
        for prefix in ["cycleway", "cycleway:both", "cycleway:right"] {
            let own = format!("{prefix}:{key}");
            let g = line(
                &[
                    ("surface", "asphalt"),
                    ("smoothness", "good"),
                    ("maxwidth", "3"),
                    ("cycleway:right", "lane"),
                    (&own, value),
                ],
                false,
            );
            assert_eq!(g.facility_facts.len(), 1);
            let f = g.facility(0).unwrap();
            assert_eq!((g.name(f.surface), f.smoothness, f.max_width), (surface, smoothness, width));
            assert!((f.speed - speed).abs() < 0.0001);
            assert!(g.facility(1).is_none());
        }
    }
    let g = line(
        &[
            ("cycleway", "lane"),
            ("cycleway:surface", "gravel"),
            ("cycleway:both:surface", "sett"),
            ("cycleway:right:surface", "asphalt"),
            ("cycleway:width", "4"),
            ("cycleway:both:width", "2"),
            ("cycleway:right:width", "invalid"),
        ],
        false,
    );
    assert_eq!(g.name(g.facility(0).unwrap().surface), "asphalt");
    assert_eq!(g.name(g.facility(1).unwrap().surface), "sett");
    assert_eq!(g.facility(0).unwrap().max_width, graph::NO_WIDTH);
    assert_eq!(g.facility(1).unwrap().max_width, 20);
}

#[test]
fn directions_and_country_reread() {
    for (kind, oneway, directions) in [
        ("track", None, [true, true]),
        ("lane", None, [true, false]),
        ("track", Some("yes"), [true, false]),
        ("lane", Some("-1"), [false, true]),
        ("lane", Some("no"), [true, true]),
    ] {
        let mut tags = vec![("cycleway:right", kind), ("cycleway:right:surface", "sett")];
        if let Some(v) = oneway {
            tags.push(("cycleway:right:oneway", v));
        }
        let g = line(&tags, false);
        assert_eq!([g.facility(0).is_some(), g.facility(1).is_some()], directions);
    }
    let g = line(&[("cycleway:left", "lane"), ("cycleway:left:surface", "sett")], true);
    assert!(g.facility(0).is_some() && g.facility(1).is_none(), "left-hand country reread");
    for kind in ["no", "separate", "shared_lane", "share_busway"] {
        assert!(line(&[("cycleway", kind), ("cycleway:surface", "sett")], false).facility_facts.is_empty());
    }
    assert!(line(&[("cycleway", "track")], false).facility_facts.is_empty());
    // A stronger track with no own facts must not borrow the painted lane's.
    let g = line(
        &[
            ("cycleway:left", "track"),
            ("cycleway:left:oneway", "no"),
            ("cycleway:right", "lane"),
            ("cycleway:right:surface", "sand"),
        ],
        false,
    );
    assert!(g.facility_facts.is_empty());
}

#[test]
fn riding_uses_facility_walking_and_reverse_keep_road() {
    let mut g = line(
        &[
            ("surface", "asphalt"),
            ("smoothness", "good"),
            ("width", "4"),
            ("cycleway:right", "lane"),
            ("cycleway:right:surface", "gravel"),
            ("cycleway:right:smoothness", "bad"),
            ("cycleway:right:width", "1.5"),
        ],
        false,
    );
    let f = g.facility_facts;
    for model in [
        "safer",
        "direct",
        "explore",
        "scofflaw",
        "gh-plain",
        "walk-direct",
        "walk-chill",
        "walk-explore",
    ] {
        for cargo in [false, true] {
            let mut p = params(model, cargo);
            p.step_free = true;
            p.hills = "avoid".into();
            let before = {
                g.facility_facts = &[];
                let m = Metric::lazy(&g, p.clone());
                [(m.weight(0), m.seconds(0)), (m.weight(1), m.seconds(1))]
            };
            g.facility_facts = f;
            let m = Metric::lazy(&g, p.clone());
            assert_eq!((m.weight(1), m.seconds(1)), before[1], "{model} reverse");
            if p.foot {
                assert_eq!((m.weight(0), m.seconds(0)), before[0], "{model} walking");
            } else {
                assert!(m.weight(0) > before[0].0 && m.seconds(0) > before[0].1, "{model} facility");
                assert_eq!(m.weight(0), Metric::cached(&g, p).weight(0));
            }
        }
    }
}

#[test]
fn pushing_against_oneway_keeps_road_facts() {
    let mut g = line(
        &[
            ("oneway", "yes"),
            ("cycleway:right", "lane"),
            ("cycleway:right:oneway", "no"),
            ("cycleway:right:surface", "sand"),
            ("oneway:bicycle", "yes"),
        ],
        false,
    );
    assert!(g.facility(1).is_some());
    // Test a facility whose direction is present but access permits riding
    // only forward (classification and permissions are independent facts).
    let mut ways = g.ways.to_vec();
    ways[0].flags &= !graph::W_BIKE_BWD;
    ways[0].level = sidewinder_core::kinds::BUSY; // Alleycat falls back to pushing too.
    g.ways = Box::leak(ways.into_boxed_slice());
    let facts = g.facility_facts;
    for model in ["safer", "scofflaw"] {
        g.facility_facts = facts;
        let m = Metric::lazy(&g, params(model, true));
        let before = (m.weight(1), m.seconds(1));
        g.facility_facts = &[];
        let m = Metric::lazy(&g, params(model, true));
        assert_eq!(before, (m.weight(1), m.seconds(1)), "{model}");
    }
}

#[test]
fn encoding_roundtrip_and_missing_section() {
    assert_eq!(std::mem::size_of::<FacilityFacts>(), 16);
    assert_eq!(std::mem::align_of::<FacilityFacts>(), 4);
    let f = FacilityFacts {
        way: 0x01020304,
        surface: 0x05060708,
        speed: 12.0,
        smoothness: 4,
        max_width: 15,
        against: 1,
        _pad: 0,
    };
    assert_eq!(bytemuck::bytes_of(&f), &[4, 3, 2, 1, 8, 7, 6, 5, 0, 0, 64, 65, 4, 15, 1, 0]);
    let g = line(&[("surface", "asphalt"), ("cycleway", "lane"), ("cycleway:surface", "sett")], false);
    let dir = std::env::temp_dir().join(format!("sidewinder-facility-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("new.byway");
    graph::save(&g, &path).unwrap();
    let back = graph::load(&path).unwrap();
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(g.facility_facts),
        bytemuck::cast_slice::<_, u8>(back.facility_facts)
    );
    let sections = sidewinder_core::sections::read(&path, graph::MAGIC).unwrap();
    let old: Vec<_> = sections
        .iter()
        .filter(|(n, _)| n.as_str() != "facility_facts")
        .map(|(n, b)| (n.as_str(), *b))
        .collect();
    let path = dir.join("old.byway");
    sidewinder_core::sections::write(&path, graph::MAGIC, &old).unwrap();
    let old = graph::load(&path).unwrap();
    assert!(old.facility_facts.is_empty());
    let m = Metric::lazy(&old, params("gh-plain", false));
    assert_eq!(m.seconds(0), old.edge_len[0] / (18.0 / 3.6));
    assert!(graph::SEARCH_SECTIONS.contains(&"facility_facts"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn smooth_track_beside_cobbles_can_be_faster_and_paint_can_be_protected() {
    let g = line(
        &[
            ("surface", "cobblestone"),
            ("smoothness", "bad"),
            ("cycleway:right", "lane"),
            ("cycleway:right:separation", "bollard"),
            ("cycleway:right:surface", "asphalt"),
            ("cycleway:right:smoothness", "good"),
            ("maxspeed:forward", "15"),
            ("maxspeed:backward", "5"),
        ],
        false,
    );
    assert_eq!(g.way_of(0).infra_for(false), sidewinder_core::kinds::INFRA_PROTECTED);
    assert_eq!(g.facility(0).unwrap().speed, 15.0);
    let m = Metric::lazy(&g, params("gh-plain", false));
    assert_eq!(m.seconds(0), g.edge_len[0] / (15.0 / 3.6));
    assert_eq!(m.seconds(1), g.edge_len[0] / (5.0 / 3.6));
}

#[test]
fn relation_speeds_alleycat_and_unsorted_input_keep_their_facility() {
    for network in [false, true] {
        let mut p = pbf::Pbf::default();
        for (id, lon) in [(1, 13.4), (2, 13.401), (3, 13.402)] {
            p.node(id, lon, 52.5, &[]);
        }
        // Deliberately reverse OSM id order, exercising by_id before spatial_ways.
        p.way(
            30,
            &[2, 3],
            &[
                ("highway", "footway"),
                ("bicycle", "no"),
                ("surface", "gravel"),
                ("cycleway:right", "lane"),
                ("cycleway:right:surface", "asphalt"),
            ],
        );
        p.way(
            20,
            &[1, 2],
            &[
                ("highway", "residential"),
                ("surface", "asphalt"),
                ("cycleway", "lane"),
                ("cycleway:surface", "sett"),
            ],
        );
        if network {
            p.bike_relation(100, 30);
        }
        let f = pbf::File::new(&p.blocks());
        let ex = Extract::read_on(&f.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
        let g = sidewinder_build::build(ex, None).unwrap().0;
        assert_eq!(g.facility_facts.len(), 3);
        assert!(g.facility_facts.windows(2).all(|p| (p[0].way, p[0].against) < (p[1].way, p[1].against)));
        for (e, &w) in g.edge_way.iter().enumerate() {
            let de = e as u32 * 2;
            let f = g.facility(de).unwrap();
            if g.ways[w as usize].osm_id == 30 {
                assert_eq!(g.name(f.surface), "asphalt");
                assert_eq!(f.speed, if network { 18.0 } else { 6.0 });
                assert_eq!(g.riding_speed(de), if network { 18.0 } else { 12.0 });
                let m = Metric::lazy(&g, params("scofflaw", false));
                assert_eq!(m.seconds(de), g.edge_len[e] / (g.riding_speed(de) / 3.6));
            } else {
                assert_eq!(g.name(f.surface), "sett");
                assert_eq!(f.speed, 12.0);
            }
        }
    }
}

#[test]
fn cargo_reads_width_and_roughness_independently_of_speed() {
    for (road, own, factor) in [
        (vec![("surface", "asphalt"), ("maxwidth", "4")], ("cycleway:right:width", "1.5"), 10.0),
        (vec![("surface", "sett")], ("cycleway:right:surface", "gravel"), 1.0 / 0.3),
    ] {
        let mut tags = road;
        tags.extend([("cycleway:right", "lane"), own]);
        let mut g = line(&tags, false);
        let p = params("gh-plain", true);
        let distance = g.edge_len[0] * p.distance_influence / 1000.0;
        let m = Metric::lazy(&g, p.clone());
        let (weight, seconds) = (m.weight(0), m.seconds(0));
        g.facility_facts = &[];
        let m = Metric::lazy(&g, p);
        assert_eq!(seconds, m.seconds(0));
        assert!(((weight - distance) / (m.weight(0) - distance) - factor).abs() < 0.0001);
    }
}

#[test]
fn landmarks_must_have_priced_the_facility_section() {
    use sidewinder_core::{landmarks, sections};
    let mut g = line(&[("surface", "cobblestone"), ("cycleway", "track"), ("cycleway:surface", "asphalt")], false);
    let facts = g.facility_facts;
    let own = landmarks::stamp_of(&g);
    g.facility_facts = &[];
    let old = landmarks::stamp_of(&g);
    assert!(old.get("facility_facts").is_none());
    g.facility_facts = facts;
    let path = std::env::temp_dir().join(format!("sidewinder-facility-stamp-{}.alt", std::process::id()));
    for (stamp, fits) in [(old, false), (own.clone(), true)] {
        let index = serde_json::json!({"format":3,"stamp":stamp,"sets":[],"tiles":[]});
        sections::write(&path, landmarks::MAGIC3, &[("index", &serde_json::to_vec(&index).unwrap())]).unwrap();
        assert_eq!(landmarks::load_all(&path, &g).is_ok(), fits);
    }
    let mut changed = facts.to_vec();
    changed[0].speed = 2.0;
    g.facility_facts = Box::leak(changed.into_boxed_slice());
    assert_ne!(landmarks::stamp_of(&g), own);
    assert!(landmarks::load_all(&path, &g).is_err());
    sections::write(&path, landmarks::MAGIC, &[("index", b"[]")]).unwrap();
    assert!(landmarks::load_all(&path, &g).is_err(), "unstamped legacy landmarks");
    g.facility_facts = &[];
    assert!(landmarks::load_all(&path, &g).is_ok(), "legacy map is unchanged");
    std::fs::remove_file(path).unwrap();
}
