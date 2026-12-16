use super::support::{Network, at, close, reference};
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{BUSY, INFRA_PROTECTED, N_SIGNALS};
use sidewinder_core::search::Search;

fn point(x: f64, y: f64) -> [i32; 2] {
    [(x / 111320.0 * 1e7).round() as i32, (y / 111320.0 * 1e7).round() as i32]
}

// West -> u -> middle -> v -> east; southbound at u, northbound at v.
// A second, northern link closes the junction box (over 40 m via bends).
fn junction(width: f64, through: bool, slip: bool, signal: Option<f64>) -> Network {
    let mut n = Network::new(&[
        point(-100.0, 0.0),
        point(0.0, 0.0),
        point(width / 2.0, 0.0),
        point(width, 0.0),
        point(width + 100.0, 0.0),
        point(0.0, 100.0),
        point(0.0, -100.0),
        point(width, -100.0),
        point(width, 100.0),
        point(0.0, signal.unwrap_or(1000.0)),
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
        let w = &mut n.edge(a, b).way;
        if through || a == 1 || a == 2 {
            w.level = BUSY;
        }
    }
    for (a, b) in [(5, 1), (1, 6), (7, 3), (3, 8)] {
        let w = &mut n.edge(a, b).way;
        if !slip || a == 5 || a == 1 {
            w.level = BUSY;
            w.flags = graph::W_BIKE | graph::W_BIKE_FWD;
        }
    }
    let s = n.edge(8, 5);
    s.way.level = BUSY;
    s.shape = vec![point(width, 100.0), point(width, 130.0), point(0.0, 130.0), point(0.0, 100.0)];
    if signal.is_some() {
        n.flags[9] = N_SIGNALS;
    }
    n
}

fn agree(g: &Graph, p: Params) {
    for m in [Metric::lazy(g, p.clone()), Metric::cached(g, p)] {
        for incoming in 0..g.n_edges() as u32 * 2 {
            let mut costs = Vec::new();
            m.turns_from(incoming, &mut costs);
            assert_eq!(costs.len(), g.out_arcs(g.head(incoming)).len());
            for (&a, &cost) in g.out_arcs(g.head(incoming)).iter().zip(&costs) {
                assert_eq!(cost, m.turn(incoming, a), "{incoming} -> {a}");
            }
        }
    }
}

#[test]
fn crossing_the_box_adds_exactly_one_price_and_routes_across() {
    let g = junction(30.0, false, false, None).build();
    let p = Params::builtin("safer", None).unwrap();
    let m = Metric::cached(&g, p.clone());
    assert_eq!(m.turn(0, 2), p.enter_busy + p.cross_busy);
    assert_eq!(m.turn(2, 4), 0.0, "internal node does not charge again");
    assert_eq!(m.turn(4, 6), 0.0);
    assert_eq!(m.turn(7, 5), p.enter_busy + p.cross_busy, "reverse entry");
    assert_eq!(m.turn(5, 3), 0.0);
    let old = Metric::cached(
        &g,
        Params {
            cross_busy: 0.0,
            cross_busy_light: 0.0,
            ..p.clone()
        },
    );
    let (src, dst) = (at(&g, 0, 0.5), at(&g, 3, 0.5));
    let got = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
    let before = Search::new(&g).route(&g, &old, &src, &dst).unwrap();
    assert_eq!(got.des, before.des);
    assert!(got.des.contains(&2) && got.des.contains(&4), "uses the median chain: {:?}", got.des);
    close(got.weight as f64, before.weight as f64 + p.cross_busy as f64, "one crossing");
    close(got.weight as f64, reference(&g, &m, &src, &dst).unwrap(), "reference route");
    agree(&g, p);
}

#[test]
fn entry_uses_the_same_nearby_signal_test() {
    let p = Params::builtin("safer", None).unwrap();
    for (distance, price) in [(24.0, p.cross_busy_light), (26.0, p.cross_busy)] {
        let g = junction(30.0, false, false, Some(distance)).build();
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.enter_busy + price);
        agree(&g, p.clone());
    }
}

#[test]
fn through_roads_slip_lanes_and_long_chains_are_not_median_links() {
    let p = Params::builtin("safer", None).unwrap();
    for (width, through, slip) in [(30.0, true, false), (30.0, false, true), (41.0, false, false)] {
        let g = junction(width, through, slip, None).build();
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), if through { p.through_busy } else { p.enter_busy });
        agree(&g, p.clone());
    }
    // Two divided roads meeting: the box's side carries the east-west road's
    // eastbound carriageway through, one way like the arms beyond it, so it
    // joins the other road's carriageways as a median link would. Riding on
    // along the named road isn't crossing it; unnamed, it can't be told apart.
    for name in [0, 1] {
        let mut n = junction(30.0, true, false, None);
        for s in &mut n.streets[0..4] {
            s.way.flags = graph::W_BIKE | graph::W_BIKE_FWD;
            s.way.name = name;
        }
        let mut g = n.build();
        g.str_offsets = Box::leak(vec![0, 0, 9].into_boxed_slice());
        g.str_bytes = b"Main Road";
        assert!(sidewinder_core::median_links::candidate(&g, 2).is_some_and(|c| !c.through_road));
        let want = p.through_busy + if name == 0 { p.cross_busy } else { 0.0 };
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), want, "name {name}");
        agree(&g, p.clone());
    }
    // The median exemption does not exempt a through-junction charge.
    // Only one busy continuation is not a through road.
    let mut n = junction(30.0, false, false, None);
    n.streets[0].way.level = BUSY;
    let g = n.build();
    assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.cross_busy + p.through_busy);
    agree(&g, p);
}

#[test]
fn a_u_turn_via_the_median_pays_on_entry_only() {
    let g = junction(30.0, false, false, None).build();
    let p = Params::builtin("safer", None).unwrap();
    let m = Metric::lazy(&g, p.clone());
    assert_eq!(m.turn(8, 2), p.left + p.left_across_busy + p.cross_busy);
    assert_eq!(m.turn(2, 4), 0.0);
    assert_eq!(m.turn(4, 14), p.left + p.left_across_busy);
    agree(&g, p);
}

#[test]
fn walking_disabled_turns_and_disabled_crossings_stay_the_same() {
    let g = junction(30.0, false, false, None).build();
    for name in ["walk-chill", "walk-direct", "walk-explore", "direct", "scofflaw"] {
        let p = Params::builtin(name, None).unwrap();
        let m = Metric::lazy(&g, p.clone());
        assert_eq!(m.turn(0, 2), if p.foot { p.cross_busy } else { 0.0 });
        assert_eq!(m.turn(2, 4), 0.0);
        agree(&g, p);
    }
    let p = Params::builtin("safer", None).unwrap();
    for (p, expected) in [
        (Params { turns: false, ..p.clone() }, 0.0),
        (
            Params {
                cross_busy: 0.0,
                cross_busy_light: 0.0,
                ..p.clone()
            },
            p.enter_busy,
        ),
    ] {
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), expected);
        agree(&g, p);
    }
    let p = Params::builtin("explore", None).unwrap();
    assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.cross_busy);
    agree(&g, p);
}

#[test]
fn the_roads_own_level_and_bike_oneway_flags_decide() {
    let p = Params::builtin("safer", None).unwrap();
    let mut n = junction(30.0, false, false, None);
    for s in &mut n.streets {
        s.way.infra = INFRA_PROTECTED;
    }
    let g = n.build();
    assert!(sidewinder_core::median_links::candidate(&g, 2).is_some_and(|c| !c.through_road));
    // A protected link is quiet to ride: the straight-on rule prices the
    // carriageway crossed, and the median entry adds nothing on top.
    assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.cross_busy);
    agree(&g, p.clone());
    let mut n = junction(30.0, false, false, None);
    for s in &mut n.streets[6..8] {
        s.way.flags |= graph::W_BIKE_BWD;
    }
    let g = n.build();
    assert!(
        sidewinder_core::median_links::candidate(&g, 2).is_none(),
        "contraflow bike access is not a one-way carriageway"
    );
    agree(&g, p);
}

#[test]
fn the_length_cutoff_is_inclusive_and_internal_branches_end_the_chain() {
    let p = Params::builtin("safer", None).unwrap();
    for (length, charged) in [(40.0, true), (40.001, false)] {
        let mut g = junction(30.0, false, false, None).build();
        let mut lengths: Vec<f32> = (0..g.n_edges()).map(|e| g.edge_len(e)).collect();
        lengths[1] = length / 2.0;
        lengths[2] = length / 2.0;
        g.set_v4_edge_len(Box::leak(lengths.into_boxed_slice()));
        assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.enter_busy + if charged { p.cross_busy } else { 0.0 });
        agree(&g, p.clone());
    }
    let mut n = junction(30.0, false, false, None);
    n.edge(2, 9); // A quiet path meeting the middle is a real junction.
    let g = n.build();
    assert!(sidewinder_core::median_links::candidate(&g, 2).is_none());
    agree(&g, p);
}

#[test]
fn opposed_and_continuation_bearings_use_local_tangents() {
    let mut g = junction(30.0, false, false, None).build();
    // Both arms at v travel north; set their local travel bearings exactly
    // 135 degrees from u's southbound 180, then just inside the cutoff.
    for (bearing, opposed) in [(4500, true), (4501, false)] {
        let mut bearings = g.de_bearing.to_vec();
        bearings[12][1] = bearing; // arriving 7 -> v
        bearings[14][0] = bearing; // departing v -> 8
        g.de_bearing = Box::leak(bearings.into_boxed_slice());
        assert_eq!(sidewinder_core::median_links::candidate(&g, 2).is_some(), opposed);
    }
    let mut g = junction(30.0, true, false, None).build();
    // Outward continuation at u is west (270); at v use east +/-30.
    for (bearing, through) in [(12000, true), (12001, false)] {
        let mut bearings = g.de_bearing.to_vec();
        bearings[6][0] = bearing;
        g.de_bearing = Box::leak(bearings.into_boxed_slice());
        assert_eq!(sidewinder_core::median_links::candidate(&g, 2).unwrap().through_road, through);
    }
    // Curved carriageways' far-away endpoint bearings must not decide.
    let mut n = junction(30.0, false, false, None);
    n.streets[4].shape = vec![point(0.0, 100.0), point(-100.0, 100.0), point(0.0, 10.0), point(0.0, 0.0)];
    let g = n.build();
    assert!(sidewinder_core::median_links::candidate(&g, 2).is_some());
    agree(&g, Params::builtin("safer", None).unwrap());
}

#[test]
fn zero_length_loops_terminate_and_do_not_make_a_median() {
    let mut n = Network::new(&[point(0.0, 0.0); 4]);
    for (a, b) in [(0, 1), (1, 2), (2, 0), (0, 3)] {
        n.edge(a, b).way.level = BUSY;
    }
    let g = n.build();
    assert!(sidewinder_core::median_links::candidate(&g, 0).is_none());
    agree(&g, Params::builtin("safer", None).unwrap());
}

#[test]
fn entry_survives_shared_street_context_and_respects_bans_and_barriers() {
    let p = Params::builtin("safer", None).unwrap();
    let mut g = junction(30.0, false, false, None).build();
    g.street_context = &[[0, 0, 0], [1, 0, 0]];
    assert_eq!(
        Metric::lazy(&g, p.clone()).turn(0, 2),
        p.cross_busy,
        "the extra price follows the existing zero context price"
    );
    agree(&g, p.clone());
    let mut flags = g.node_flags.to_vec();
    flags[1] = u32::from(sidewinder_core::kinds::N_TURN_BAN);
    g.node_flags = Box::leak(flags.into_boxed_slice());
    g.turn_bans = &[[0, 2]];
    assert!(Metric::lazy(&g, p.clone()).turn(0, 2).is_infinite());
    agree(&g, p.clone());
    let mut flags = g.node_flags.to_vec();
    flags[1] = u32::from(sidewinder_core::kinds::N_BLOCKS_BIKE);
    g.node_flags = Box::leak(flags.into_boxed_slice());
    agree(&g, p);
}

#[test]
fn large_junction_fallback_agrees_too() {
    let mut n = junction(30.0, false, false, None);
    for _ in 0..16 {
        n.edge(1, 9);
    }
    let g = n.build();
    let p = Params::builtin("safer", None).unwrap();
    assert_eq!(Metric::lazy(&g, p.clone()).turn(0, 2), p.enter_busy + p.cross_busy);
    agree(&g, p);
}

#[test]
fn a_ramp_does_not_end_a_median_chain_and_old_closed_trunks_still_do() {
    for (class, expected) in [
        (sidewinder_core::kinds::RoadClass::Motorway, true),
        (sidewinder_core::kinds::RoadClass::Trunk, false),
    ] {
        let mut n = junction(30.0, false, false, None);
        let w = &mut n.edge(2, 9).way;
        w.flags = 0;
        w.flags3 = graph::W3_CLOSED;
        w.foot = 0;
        w.level = BUSY;
        w.road_class = class as u8;
        let g = n.build();
        assert_eq!(sidewinder_core::median_links::candidate(&g, 2).is_some(), expected);
    }
}
