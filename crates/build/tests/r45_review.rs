//! Tag counterexamples from the independent #45 review.
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod support;

use sidewinder_build::tags::{self, Tags};
use sidewinder_core::{
    cost::{Metric, Params},
    graph, kinds,
};

struct Way<'a>(&'a [(&'a str, &'a str)]);
impl Tags for Way<'_> {
    fn tag(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        for &(k, v) in self.0 {
            f(k, v);
        }
    }
}

#[test]
fn explicit_side_directions_override_general_contraflow_permission() {
    let w = Way(&[
        ("highway", "secondary"),
        ("oneway", "yes"),
        ("cycleway:left", "lane"),
        ("cycleway:right", "lane"),
        ("cycleway:both:oneway", "no"),
        ("cycleway:left:oneway", "yes"),
        ("cycleway:right:oneway", "yes"),
    ]);
    assert_eq!(tags::bike_infra_directions(&w), (kinds::INFRA_PAINT, kinds::INFRA_NONE));
    assert_eq!(tags::bike_directions(&w), (true, false), "both lanes explicitly run with traffic");
}

#[test]
fn explicit_side_directions_override_general_values_in_both_street_flows() {
    for (flow, with_flow, expected) in [("yes", "yes", (true, false)), ("-1", "-1", (false, true))] {
        for general in ["cycleway:both:oneway", "cycleway:oneway"] {
            for cancelled in ["no", "separate"] {
                let tags = [
                    ("highway", "secondary"),
                    ("oneway", flow),
                    ("cycleway:left", "lane"),
                    ("cycleway:right", cancelled),
                    (general, "no"),
                    ("cycleway:left:oneway", with_flow),
                ];
                assert_eq!(tags::bike_directions(&Way(&tags)), expected, "{tags:?}");
            }
        }
    }
}

#[test]
fn a_side_with_nothing_on_it_does_not_open_the_road() {
    // The general two-way tag reaches the left side, which has no lane.
    let w = Way(&[
        ("highway", "secondary"),
        ("oneway", "yes"),
        ("cycleway:right", "lane"),
        ("cycleway:right:oneway", "yes"),
        ("cycleway:both:oneway", "no"),
    ]);
    assert_eq!(tags::bike_directions(&w), (true, false));
    // A plain lane key reaches both sides, and so does the two-way tag.
    let w = Way(&[("highway", "secondary"), ("oneway", "yes"), ("cycleway", "lane"), ("cycleway:oneway", "no")]);
    assert_eq!(tags::bike_directions(&w), (true, true));
}

#[test]
fn an_absent_separately_mapped_lane_does_not_open_the_road() {
    let w = Way(&[
        ("highway", "secondary"),
        ("oneway", "yes"),
        ("cycleway:right", "separate"),
        ("cycleway:right:oneway", "-1"),
    ]);
    assert_eq!(tags::bike_directions(&w), (true, false), "the contraflow belongs to another way");
}

fn stretch(tags: &[(&str, &str)]) -> graph::Graph {
    let mut n = support::Network::new(&[[-900000000, 380000000], [-899977200, 380000000]]);
    let (way, speed) = tags::way_info(&Way(tags), 1, &mut |_| 0).unwrap();
    let e = n.edge(0, 1);
    e.way = way;
    e.riding_speed = Some(speed);
    n.build()
}

#[test]
fn protected_paint_is_priced_as_a_separate_cycleway() {
    let road = stretch(&[("highway", "primary"), ("cycleway", "lane"), ("cycleway:separation", "bollard")]);
    let path = stretch(&[("highway", "cycleway")]);
    assert_eq!(road.way_of(0).infra_for(false), kinds::INFRA_PROTECTED);
    let p = Params::builtin("safer", None).unwrap();
    let actual = Metric::lazy(&road, p.clone()).weight(0);
    let expected = Metric::lazy(&path, p.clone()).weight(0);
    assert!((actual - expected).abs() < 0.001, "protected paint {actual}, separate cycleway {expected}");
    // A contraflow track (`opposite_track`), which GraphHopper credits only a lane's step.
    let contraflow = stretch(&[("highway", "secondary"), ("oneway", "yes"), ("cycleway", "opposite_track")]);
    assert_eq!(contraflow.way_of(0).infra_for(true), kinds::INFRA_PROTECTED);
    let actual = Metric::lazy(&contraflow, p).weight(1);
    assert!((actual - expected).abs() < 0.001, "contraflow track {actual}, separate cycleway {expected}");
}
