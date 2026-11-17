//! Walking review regressions (#58, #59) through the real PBF importer.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;

use sidewinder_build::{conditional::Date, osm::Extract};
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
};

fn crossing(way_tags: &[(&str, &str)], signals: bool) -> graph::Graph {
    let mut p = pbf::Pbf::default();
    for (id, lon, lat) in [(1, -90.001, 38.0), (2, -90.0, 38.0), (3, -89.999, 38.0), (4, -90.0, 37.999), (5, -90.0, 38.001)] {
        let tags: &[(&str, &str)] = if id != 2 {
            &[]
        } else if signals {
            &[("highway", "crossing"), ("crossing", "traffic_signals")]
        } else {
            &[("highway", "crossing")]
        };
        p.node(id, lon, lat, tags);
    }
    p.way(10, &[1, 2, 3], way_tags);
    p.way(20, &[4, 2, 5], &[("highway", "secondary"), ("maxspeed", "60")]);
    let f = pbf::File::new(&p.blocks());
    let ex = Extract::read_on(&f.0, &std::env::temp_dir(), Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}

#[test]
fn signals_on_crossing_ways_and_nodes_have_the_same_walking_price() {
    for way_signal in [[("crossing", "traffic_signals")], [("crossing:signals", "yes")]] {
        let mut tags = vec![("highway", "footway"), ("footway", "crossing")];
        tags.extend(way_signal);
        let on_way = crossing(&tags, false);
        let on_node = crossing(&[("highway", "footway"), ("footway", "crossing")], true);
        let unlit = crossing(&[("highway", "footway"), ("footway", "crossing")], false);
        for g in [&on_way, &on_node, &unlit] {
            let v = g.node_osm.iter().position(|&n| n == 2).unwrap() as u32;
            let arcs: Vec<_> = g.out_arcs(v).iter().copied().filter(|&a| g.way_of(a).osm_id == 10).collect();
            assert_eq!(arcs.len(), 2);
            for name in ["walk-chill", "walk-direct", "walk-explore"] {
                let p = Params::builtin(name, None).unwrap();
                let expected = if std::ptr::eq(g, &unlit) { p.cross_busy } else { p.cross_busy_light };
                for m in [Metric::lazy(g, p.clone()), Metric::cached(g, p)] {
                    for (a, b) in [(arcs[0] ^ 1, arcs[1]), (arcs[1] ^ 1, arcs[0])] {
                        assert_eq!(m.turn(a, b), expected, "{name}: {tags:?}");
                        let mut turns = Vec::new();
                        m.turns_from(a, &mut turns);
                        let i = g.out_arcs(v).iter().position(|&out| out == b).unwrap();
                        assert_eq!(turns[i], expected);
                    }
                }
            }
        }
    }
}

#[test]
fn side_qualified_sidewalks_change_stored_walking_priority_only() {
    for (value, plain) in [("yes", "both"), ("no", "no"), ("separate", "separate")] {
        let side = crossing(&[("highway", "secondary"), ("sidewalk:both", value)], false);
        let plain = crossing(&[("highway", "secondary"), ("sidewalk", plain)], false);
        let wi = |g: &graph::Graph| *g.ways.iter().find(|w| w.osm_id == 10).unwrap();
        let (a, b) = (wi(&side), wi(&plain));
        assert_eq!(a.foot_priority, b.foot_priority);
        assert_eq!(
            (a.bike_priority, a.bike_speed_fwd, a.bike_speed_bwd, a.flags),
            (b.bike_priority, b.bike_speed_fwd, b.bike_speed_bwd, b.flags)
        );
    }
}
