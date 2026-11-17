use crate::support::Network;
use sidewinder_core::crossings::{Index, data};
use sidewinder_core::graph::Graph;
use sidewinder_core::kinds::{BUSY, N_SIGNALS, N_STOP, N_STOP_ALL, QUIET, RoadClass};

const ORIGIN: [f64; 2] = [-90.25, 38.6];

fn point(x: f64, y: f64) -> [i32; 2] {
    [
        ((ORIGIN[0] + x / (ORIGIN[1].to_radians().cos() * 111320.0)) * 1e7).round() as i32,
        ((ORIGIN[1] + y / 110540.0) * 1e7).round() as i32,
    ]
}

fn degrees(x: f64, y: f64) -> [f64; 2] {
    [ORIGIN[0] + x / (ORIGIN[1].to_radians().cos() * 111320.0), ORIGIN[1] + y / 110540.0]
}

/// A busy street north-south through the origin, split at a stop sign `at`
/// metres south of where a line east-west crosses it; `flags` on that node,
/// a quiet spur from it if `spur`, and a light at the crossing if `light`.
fn street(at: f64, flags: u16, spur: bool, light: bool) -> Graph {
    let mut n = Network::new(&[point(0.0, -150.0), point(0.0, -at), point(0.0, 150.0), point(-40.0, -at), point(0.0, 0.0)]);
    for (a, b) in [(0, 1), (1, 4), (4, 2)] {
        let w = &mut n.edge(a, b).way;
        w.name = 1;
        w.road_class = RoadClass::Primary as u8;
        w.level = BUSY;
    }
    if spur {
        n.edge(1, 3).way.level = QUIET;
    }
    n.flags[1] = flags;
    if light {
        n.flags[4] = N_SIGNALS;
    }
    let mut g = n.build();
    g.str_offsets = &[0, 0, 4];
    g.str_bytes = b"Main";
    g
}

fn stop(g: &Graph) -> Option<&'static str> {
    let found = Index::new(g).crossings(g, &[degrees(-100.0, 0.0), degrees(100.0, 0.0)]);
    assert_eq!(found.len(), 1);
    found[0].stop
}

#[test]
fn a_crossing_knows_what_stops_the_busy_traffic() {
    assert_eq!(
        stop(&street(10.0, N_STOP, false, false)),
        Some("approach"),
        "a stop sign on the busy street's approach"
    );
    assert_eq!(stop(&street(10.0, N_STOP | N_STOP_ALL, false, false)), Some("all"), "an all-way stop");
    assert_eq!(
        stop(&street(10.0, N_STOP | N_STOP_ALL, true, false)),
        Some("all"),
        "all-way, on the junction with a side street"
    );
    assert_eq!(
        stop(&street(10.0, N_STOP, true, false)),
        None,
        "a bare stop where a side street meets: whose traffic?"
    );
    assert_eq!(stop(&street(2.0, N_STOP, false, false)), None, "under 3 m: the junction's own sign");
    assert_eq!(stop(&street(40.0, N_STOP | N_STOP_ALL, false, false)), None, "too far");
    assert_eq!(stop(&street(10.0, N_STOP | N_STOP_ALL, false, true)), None, "lit wins");
    // The bench's export carries the same stops for the ruler.
    let g = street(10.0, N_STOP | N_STOP_ALL, false, false);
    assert_eq!(data(&g, [-180.0, -90.0, 180.0, 90.0])["stops"].as_array().unwrap().len(), 1);
    let g = street(10.0, N_STOP, true, false);
    assert!(data(&g, [-180.0, -90.0, 180.0, 90.0])["stops"].as_array().unwrap().is_empty());
}
