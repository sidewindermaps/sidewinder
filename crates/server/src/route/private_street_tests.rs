//! Private streets for riders through the HTTP answers (#92): a waypoint
//! inside a gate ends both its legs there, `/v1/snap` places a point inside
//! on its street, and Alleycat's liberties name the private street.
use crate::support::{Network, at};
use crate::*;
use sidewinder_core::graph;
use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT, RiderWay};

/// A street grid with a private cul-de-sac from its corner (the last stretch),
/// its rider facts set as the build sets them.
fn estate() -> (&'static Graph, u32) {
    let side = 12;
    let mut nodes: Vec<[i32; 2]> = (0..side * side).map(|i| [(i % side) * 10_000, (i / side) * 10_000]).collect();
    nodes.push([-20_000, -20_000]);
    let mut n = Network::new(&nodes);
    for i in 0..side * side {
        if i % side + 1 < side {
            n.edge(i as u32, i as u32 + 1);
        }
        if i / side + 1 < side {
            n.edge(i as u32, (i + side) as u32);
        }
    }
    n.edge(0, (side * side) as u32);
    let mut g = n.build();
    let e = g.n_edges() as u32 - 1;
    let mut ways = g.ways.to_vec();
    let w = &mut ways[e as usize];
    let modifiers = RiderWay {
        way: e,
        bike_priority: w.bike_priority,
        modes: RIDER_BIKE | RIDER_FOOT,
        flags: w.flags & (graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT),
        foot: w.foot,
        foot_priority: w.foot_priority,
        flags3: graph::W3_PRIVATE,
        _pad: [0; 3],
    };
    w.flags &= !(graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT);
    w.foot = 0;
    w.bike_priority = 0.0;
    w.foot_priority = 0;
    w.flags3 = graph::W3_CLOSED;
    g.ways = ways.leak();
    g.rider_ways = vec![modifiers].leak();
    g.bike_ends = vec![[e, 1]].leak();
    g.foot_ends = vec![[e, 1]].leak();
    let words = g.n_edges().div_ceil(32);
    let mut bits = vec![0u32; words * 2];
    bits[e as usize / 32] |= 1 << (e % 32);
    bits[words + e as usize / 32] |= 1 << (e % 32);
    g.rider_end_bits = bits.leak();
    g.rider_islands = vec![0; words * 2].leak();
    g.rider_ends = true;
    (Box::leak(Box::new(g)), e)
}

fn on_street(g: &Graph, e: u32, answer: &Value) -> bool {
    let pts = g.edge_points(e as usize);
    let (lo, hi) = (graph::to_deg(pts[0][0].min(pts[1][0])), graph::to_deg(pts[0][0].max(pts[1][0])));
    answer["geometry"]["coordinates"].as_array().unwrap().iter().any(|c| {
        let lon = c[0].as_f64().unwrap();
        lon < lo.max(hi) - 1e-5 && lon > lo.min(hi) + 1e-5
    })
}

#[test]
fn a_waypoint_inside_a_gate_ends_both_legs_on_its_street() {
    let (g, e) = estate();
    let on = App::of(Map::new(g).with_rider_ends(true));
    let off = App::of(Map::new(g));
    let house = at(g, e, 0.9).point;
    let (a, b) = (at(g, 100, 0.5).point, at(g, 150, 0.5).point);
    for (mode, profile) in [
        ("bike", "safer"),
        ("bike", "direct"),
        ("bike", "explore"),
        ("bike", "scofflaw"),
        ("walk", "chill"),
        ("walk", "direct"),
        ("walk", "explore"),
    ] {
        let body: RouteBody = crate::street::read(json!({"mode": mode, "profile": profile, "waypoints": [a, house, b]})).unwrap();
        let answer = on.route(&body).unwrap();
        assert!(on_street(g, e, &answer), "{mode} {profile}: into the estate and out");
        let today = off.route(&body).unwrap();
        assert!(!on_street(g, e, &today), "{mode} {profile}: off, as today");
        // /v1/snap places the point where /v1/route does.
        let snap: SnapBody = crate::street::read(json!({"mode": mode, "profile": profile, "point": at(g, e, 0.5).point, "maxDistance": 50})).unwrap();
        assert!(on.snap(&snap).unwrap()["distance"].as_f64().unwrap() < 1.0, "{mode} {profile}");
        assert!(off.snap(&snap).is_err(), "{mode} {profile}: nothing near today");
    }
    // Alleycat home to its own estate takes no liberty: any route may (the
    // liberty is for estates neither end is in; core's two-gate test).
    let body: RouteBody = crate::street::read(json!({"mode": "bike", "profile": "scofflaw", "waypoints": [a, house]})).unwrap();
    let answer = on.route(&body).unwrap();
    assert!(on_street(g, e, &answer));
    let kinds: Vec<&str> = answer["liberties"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert!(!kinds.contains(&"private"), "{answer}");
}

#[test]
fn the_matrix_reaches_a_point_inside_a_gate_as_a_route_does() {
    // #86: each matrix answer is the route's, from outside in, inside
    // out, and to points on either side of the estate.
    let (g, e) = estate();
    let on = App::of(Map::new(g).with_rider_ends(true));
    let house = at(g, e, 0.9).point;
    let (a, b, c) = (at(g, 100, 0.5).point, at(g, 150, 0.5).point, at(g, 3, 0.2).point);
    for (mode, profile) in [("bike", "safer"), ("bike", "scofflaw"), ("walk", "chill"), ("walk", "direct")] {
        for (from, to) in [(a, vec![house, b, c]), (house, vec![a, b, c]), (c, vec![house, a])] {
            let body: MatrixBody = crate::street::read(json!({"mode": mode, "profile": profile, "from": from, "to": to, "maxDuration": 3600})).unwrap();
            let results = on.matrix(&body).unwrap()["results"].clone();
            for (i, p) in to.iter().enumerate() {
                let body: RouteBody = crate::street::read(json!({"mode": mode, "profile": profile, "waypoints": [from, p]})).unwrap();
                let route = on.route(&body).unwrap();
                for k in ["duration", "distance"] {
                    assert_eq!(results[i][k].as_f64(), route[k].as_f64(), "{mode} {profile} {from:?} -> {p:?}: {k}");
                }
            }
        }
    }
}

#[test]
fn a_heads_up_on_a_private_street_inside_a_gate_counts() {
    let (g, e) = estate();
    let on = App::of(Map::new(g).with_rider_ends(true));
    let off = App::of(Map::new(g));
    let (a, house) = (at(g, 100, 0.5).point, at(g, e, 0.9).point);
    for (mode, profile) in [("bike", "safer"), ("walk", "chill")] {
        let body = |penalty: f64| -> RouteBody {
            crate::street::read(json!({"mode": mode, "profile": profile, "waypoints": [a, house],
                "avoid": [{"id": "dog", "point": at(g, e, 0.5).point, "radius": 10, "penalty": penalty}]}))
            .unwrap()
        };
        let answer = on.route(&body(600.0)).unwrap();
        assert_eq!(answer["avoid"]["matched"], json!(["dog"]), "{mode}: {answer}");
        assert_eq!(answer["avoid"]["used"], json!(["dog"]), "{mode}: the only way to the house");
        // Its price is paid: the same trip without the heads-up costs less.
        let free = on.route(&body(0.0)).unwrap();
        assert!(answer["duration"].as_f64() == free["duration"].as_f64(), "{mode}: a price, not time");
        // Today's rules don't reach the street, and so don't match it.
        assert_eq!(off.route(&body(600.0)).unwrap()["avoid"]["matched"], json!([]), "{mode}");
    }
}
