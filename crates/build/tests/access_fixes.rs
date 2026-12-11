//! Pro review regressions (#55, #56, #57, #62), through the PBF importer.
use sidewinder_osm::test_support as pbf;

use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, Graph},
    search::{Search, Snap},
};

fn line(way_tags: &[(&str, &str)], node_tags: &[(&str, &str)]) -> Graph {
    let mut p = pbf::Pbf::default();
    for id in 1..=4 {
        p.node(id, -90.0 + id as f64 * 0.001, 38.0, if id == 2 { node_tags } else { &[] });
    }
    p.way(10, &[1, 2], &[("highway", "residential")]);
    p.way(20, &[2, 3], way_tags);
    p.way(30, &[3, 4], &[("highway", "residential")]);
    let f = pbf::File::new(&p.blocks());
    let ex = Extract::read_on(&f.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}

fn snap(g: &Graph, id: i64) -> Snap {
    let edge = (0..g.n_edges()).find(|&e| g.way_cold(g.edge_way(e)).osm_id() == id).unwrap() as u32;
    let a = g.coord(g.edge_from(edge as usize));
    let b = g.coord(g.edge_to(edge as usize));
    Snap {
        edge,
        frac: 0.5,
        point: [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5],
        seg: 0,
        dist_m: 0.0,
        original: None,
    }
}

fn routes(g: &Graph, model: &str, back: bool) -> bool {
    let m = Metric::lazy(g, Params::builtin(model, None).unwrap());
    let (a, b) = if back { (30, 10) } else { (10, 30) };
    Search::new(g).route(g, &m, &snap(g, a), &snap(g, b)).is_some()
}

#[test]
fn no_pushing_against_a_cycleway_when_foot_is_forbidden() {
    let g = line(&[("highway", "cycleway"), ("oneway", "yes"), ("foot", "no")], &[]);
    let wi = g.way_of(snap(&g, 20).edge * 2);
    assert!(!wi.has(graph::W_FOOT));
    for model in ["safer", "direct", "explore", "scofflaw"] {
        assert!(routes(&g, model, false), "riding forward: {model}");
        assert!(!routes(&g, model, true), "illegal reverse push: {model}");
    }
}

#[test]
fn pushing_obeys_stored_foot_direction_in_both_way_orders() {
    for (oneway, key, back) in [("yes", "foot:backward", true), ("-1", "foot:forward", false)] {
        let g = line(&[("highway", "cycleway"), ("oneway", oneway), (key, "no")], &[]);
        for model in ["safer", "direct", "explore", "scofflaw"] {
            assert!(!routes(&g, model, back), "{oneway} {key}: {model}");
            assert!(routes(&g, model, !back), "riding remains legal: {model}");
        }
    }
}

#[test]
fn legal_reverse_pushing_keeps_the_existing_speed_and_priority() {
    for highway in ["cycleway", "residential"] {
        let g = line(&[("highway", highway), ("oneway", "yes")], &[]);
        for model in ["safer", "direct", "explore", "scofflaw"] {
            assert!(routes(&g, model, true), "legal push: {highway} {model}");
        }
        // Plain cost isolates the old 6 km/h cap and half priority,
        // halved again for a reverse cycleway push (the 0.15.0 rule).
        let de = snap(&g, 20).edge * 2 + 1;
        let wi = g.way_of(de);
        let m = Metric::lazy(
            &g,
            Params {
                rules: "plain".into(),
                distance_influence: 0.0,
                ..Params::default()
            },
        );
        let secs = g.edge_len((de >> 1) as usize) / (6.0 / 3.6);
        let priority = wi.bike_priority * if highway == "cycleway" { 0.25 } else { 0.5 };
        assert!((m.seconds(de) - secs).abs() < 0.001);
        assert!((m.weight(de) - secs / priority).abs() < 0.001);
    }
}

#[test]
fn reverse_cycleway_pushing_keeps_barriers_and_roundabouts_closed() {
    let g = line(&[("highway", "cycleway"), ("oneway", "yes")], &[("barrier", "gate"), ("bicycle", "no")]);
    let roundabout = line(&[("highway", "cycleway"), ("junction", "roundabout")], &[]);
    for model in ["safer", "direct", "explore", "scofflaw"] {
        assert!(!routes(&g, model, true), "bike barrier: {model}");
        assert!(!routes(&roundabout, model, true), "reverse roundabout: {model}");
        assert!(routes(&roundabout, model, false));
    }
}

fn assert_foot(tags: &[(&str, &str)], expected: (bool, bool)) {
    let g = line(tags, &[]);
    let wi = g.way_of(snap(&g, 20).edge * 2);
    assert_eq!((wi.foot & graph::FOOT_FWD != 0, wi.foot & graph::FOOT_BWD != 0), expected, "{tags:?}");
    assert_eq!(wi.has(graph::W_FOOT), expected.0 || expected.1, "{tags:?}");
    for model in ["walk-direct", "walk-chill", "walk-explore"] {
        assert_eq!(routes(&g, model, false), expected.0, "forward {model}: {tags:?}");
        assert_eq!(routes(&g, model, true), expected.1, "backward {model}: {tags:?}");
    }
}

#[test]
fn directional_walking_resolves_each_access_value_independently() {
    // Paris ways 223726790 and 1448499723 (directional foot access tags).
    assert_foot(
        &[("highway", "residential"), ("foot:forward", "private"), ("foot:backward", "permissive")],
        (false, true),
    );
    assert_foot(&[("highway", "residential"), ("foot:forward", "no"), ("foot:backward", "no")], (false, false));
    for deny in ["no", "private", "restricted", "military", "emergency"] {
        for allow in ["yes", "designated", "official", "permissive"] {
            assert_foot(&[("highway", "residential"), ("foot:forward", deny), ("foot:backward", allow)], (false, true));
            assert_foot(&[("highway", "residential"), ("foot:forward", allow), ("foot:backward", deny)], (true, false));
        }
    }
}

#[test]
fn directional_walking_uses_general_access_and_oneway_only_as_fallbacks() {
    type FootCase = (&'static [(&'static str, &'static str)], (bool, bool));
    let cases: &[FootCase] = &[
        (&[("foot:forward", "private")], (false, true)),
        (&[("foot:backward", "private")], (true, false)),
        (&[("foot:forward", "yes")], (true, true)),
        (&[("foot:backward", "permissive")], (true, true)),
        (&[("foot", "no")], (false, false)),
        (&[("foot", "no"), ("foot:forward", "yes")], (true, false)),
        (&[("access", "private"), ("foot:backward", "designated")], (false, true)),
        (&[("access", "private"), ("foot", "permissive"), ("foot:backward", "no")], (true, false)),
        (&[("oneway:foot", "-1")], (false, true)),
        (&[("oneway:foot", "yes"), ("foot:backward", "permissive")], (true, true)),
        (&[("oneway:foot", "-1"), ("foot:backward", "private")], (false, false)),
        (&[("oneway:foot", "-1"), ("foot:forward", "yes")], (true, true)),
        (&[("oneway", "yes")], (true, true)),
        (&[("foot:forward", "unknown")], (true, true)),
        (&[("foot", "no"), ("foot:forward", "unknown")], (false, false)),
        (&[("foot:forward", " no ; permissive "), ("foot:backward", " private ")], (true, false)),
    ];
    for &(extra, expected) in cases {
        let mut tags = vec![("highway", "residential")];
        tags.extend_from_slice(extra);
        assert_foot(&tags, expected);
    }
    for highway in ["footway", "steps"] {
        assert_foot(&[("highway", highway), ("oneway", "yes")], (true, false));
        assert_foot(&[("highway", highway), ("oneway", "-1")], (false, true));
        assert_foot(&[("highway", highway), ("oneway", "yes"), ("oneway:foot", "no")], (true, true));
        assert_foot(&[("highway", highway), ("oneway", "yes"), ("foot:backward", "yes")], (true, true));
    }
}

fn assert_modes(tags: &[(&str, &str)], expected: (bool, bool)) {
    let g = line(tags, &[]);
    let wi = g.ways_iter().find(|w| w.osm_id == 20);
    assert_eq!(
        (wi.is_some_and(|w| w.has(graph::W_BIKE)), wi.is_some_and(|w| w.has(graph::W_FOOT))),
        expected,
        "{tags:?}"
    );
    for model in ["safer", "direct", "explore"] {
        assert_eq!(routes(&g, model, false), expected.0, "{model}: {tags:?}");
        assert_eq!(routes(&g, model, true), expected.0, "reverse {model}: {tags:?}");
    }
    assert_eq!(routes(&g, "walk-direct", false), expected.1, "walk: {tags:?}");
    assert_eq!(routes(&g, "walk-direct", true), expected.1, "reverse walk: {tags:?}");
}

#[test]
fn ordinary_permit_restricts_only_the_affected_mode_and_allows_specific_permissions() {
    for highway in ["residential", "cycleway"] {
        for (key, expected) in [("access", (false, false)), ("bicycle", (false, true)), ("foot", (true, false))] {
            assert_modes(&[("highway", highway), (key, "permit")], expected);
        }
        for allow in ["yes", "designated", "official", "permissive", "dismount"] {
            assert_modes(&[("highway", highway), ("access", "permit"), ("bicycle", allow)], (true, false));
        }
        for allow in ["yes", "designated", "official", "permissive"] {
            assert_modes(&[("highway", highway), ("access", "permit"), ("foot", allow)], (false, true));
        }
        assert_modes(&[("highway", highway), ("access", "yes"), ("bicycle", "permit")], (false, true));
        assert_modes(&[("highway", highway), ("access", "yes"), ("foot", "permit")], (true, false));
    }
    assert_foot(
        &[("highway", "residential"), ("foot:forward", "permit"), ("foot:backward", "permissive")],
        (false, true),
    );
    assert_foot(
        &[("highway", "residential"), ("foot:forward", "yes"), ("foot:backward", "permit")],
        (true, false),
    );
}

#[test]
fn conditional_permit_keeps_existing_date_and_mode_precedence() {
    for (key, expected) in [
        ("access:conditional", (false, false)),
        ("bicycle:conditional", (false, true)),
        ("foot:conditional", (true, false)),
        ("vehicle:conditional", (false, true)),
    ] {
        assert_modes(&[("highway", "residential"), (key, "permit @ Oct")], expected);
        assert_modes(&[("highway", "residential"), (key, "permit @ Nov")], (true, true));
        assert_modes(&[("highway", "residential"), (key, "permit @ (Mo-Fr 08:00-18:00)")], (true, true));
    }
    assert_modes(
        &[("highway", "residential"), ("access:conditional", "permit @ Oct"), ("bicycle", "yes")],
        (true, false),
    );
    assert_modes(
        &[("highway", "residential"), ("access:conditional", "permit @ Oct"), ("foot", "yes")],
        (false, true),
    );
    assert_modes(
        &[("highway", "residential"), ("access", "permit"), ("bicycle:conditional", "yes @ Oct")],
        (true, false),
    );
    assert_modes(
        &[("highway", "residential"), ("access", "permit"), ("foot:conditional", "yes @ Oct")],
        (false, true),
    );
}

fn assert_speed(extra: &[(&str, &str)], expected: f32) {
    let mut tags = vec![("highway", "residential")];
    tags.extend_from_slice(extra);
    let g = line(&tags, &[]);
    let de = snap(&g, 20).edge * 2;
    let wi = g.way_of(de);
    assert!((wi.bike_speed_fwd - expected).abs() < 0.001, "stored forward {}: {tags:?}", wi.bike_speed_fwd);
    assert!((wi.bike_speed_bwd - expected).abs() < 0.001, "stored backward {}: {tags:?}", wi.bike_speed_bwd);
    for direction in [de, de + 1] {
        assert!((g.riding_speed(direction) - expected).abs() < 0.001, "riding speed: {tags:?}");
    }
}

#[test]
fn chipseal_is_stored_as_paved_speed_after_import() {
    assert_speed(&[("surface", "chipseal")], 18.0);
    assert_speed(&[("surface", "chipseal"), ("tracktype", "grade2")], 14.0);
    assert_speed(&[("surface", "chipseal"), ("smoothness", "bad")], 12.6);
    assert_speed(&[("surface", "chipseal"), ("maxspeed", "10")], 10.0);
}

#[test]
fn unhewn_cobblestone_keeps_the_cautious_cobblestone_speed() {
    assert_speed(&[("surface", "unhewn_cobblestone")], 8.0);
    assert_speed(&[("surface", "cobblestone")], 8.0);
}

#[test]
fn uncertain_surfaces_keep_the_existing_fallback() {
    assert_speed(&[], 18.0);
    assert_speed(&[("surface", "asphalt")], 18.0);
    for surface in ["unknown", "invented_surface", "tiles", "rock", "concrete:tiles", "asphalt;gravel"] {
        assert_speed(&[("surface", surface)], 4.0);
    }
    // Preserve the existing tracktype fallback; this patch does not retune it.
    assert_speed(&[("surface", "invented_surface"), ("tracktype", "grade2")], 14.0);
}
