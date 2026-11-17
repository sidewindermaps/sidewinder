//! Private streets for riders (#92; docs/DRIVING.md, "Step 9, as built").
//! The rule, gates, snapping, liberties, landmarks and fallbacks on small
//! networks whose rider facts are set as the build sets them.
use crate::support::{Network, at, close, unsided};
use sidewinder_core::cost::{Liberty, Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{N_BARRIER, N_BLOCKS_BIKE, N_BLOCKS_FOOT, N_PRIVATE_BIKE, N_PRIVATE_FOOT};
use sidewinder_core::plan::Planner;
use sidewinder_core::rider_ends::{self, RIDER_BIKE, RIDER_FOOT, RiderWay, View};
use sidewinder_core::snap::{MIN_NETWORK_EDGES, Snapper};
use sidewinder_core::{landmarks, search::Search};

const BUILTINS: [&str; 7] = ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"];

fn builtin(name: &str) -> Params {
    unsided(Params::builtin(name, None).unwrap())
}

/// Close `streets` to riders as the build keeps a private street, with
/// their opened facts beside, and set each mode's areas as given.
pub(crate) fn private(g: &mut Graph, streets: &[u32], areas: &[[u32; 2]], modes: u8) {
    let mut ways = g.ways.to_vec();
    let mut riders = Vec::new();
    let words = g.n_edges().div_ceil(32);
    let mut bits = vec![0u32; words * 2];
    for &e in streets {
        let way = g.edge_way[e as usize];
        let w = &mut ways[way as usize];
        riders.push(RiderWay {
            way,
            bike_priority: w.bike_priority,
            modes,
            flags: w.flags & (graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT),
            foot: w.foot,
            foot_priority: w.foot_priority,
            flags3: graph::W3_PRIVATE,
            _pad: [0; 3],
        });
        // Kept closed to both (`access=private`, with `bicycle=no` or
        // `foot=no` where only the other mode is ends-only).
        w.flags &= !(graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT);
        w.bike_priority = 0.0;
        w.foot = 0;
        w.foot_priority = 0;
        w.flags3 = graph::W3_CLOSED;
        if modes & RIDER_BIKE != 0 {
            bits[e as usize / 32] |= 1 << (e % 32);
        }
        if modes & RIDER_FOOT != 0 {
            bits[words + e as usize / 32] |= 1 << (e % 32);
        }
    }
    riders.sort_by_key(|r| r.way);
    g.ways = ways.leak();
    g.rider_ways = riders.leak();
    let mut rows = areas.to_vec();
    rows.sort();
    g.bike_ends = rows.clone().leak();
    g.foot_ends = rows.leak();
    g.rider_end_bits = bits.leak();
    g.rider_islands = vec![0; words * 2].leak();
    g.rider_ends = true;
}

/// Public detours A-U-B (e0, e1) and B-V-T (e2, e3); private streets A-B
/// (e4) and B-T (e5), one area. Today's facts on `open == false`.
fn estate(open: bool) -> Graph {
    let mut n = Network::new(&[[0, 0], [0, 100_000], [10_000, 0], [20_000, 0], [20_000, 100_000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 4), (4, 3), (0, 2), (2, 3)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    if !open {
        private(&mut g, &[4, 5], &[[4, 1], [5, 1]], RIDER_BIKE | RIDER_FOOT);
    }
    g
}

fn uses(found: &sidewinder_core::search::Found, e: u32) -> bool {
    found.des.iter().any(|&de| de >> 1 == e)
}

#[test]
fn private_streets_serve_a_trips_ends_for_every_profile_and_alleycat_anywhere() {
    let g = estate(false);
    let (outside, beyond, inside) = (at(&g, 0, 0.05), at(&g, 3, 0.95), at(&g, 4, 0.5));
    for name in BUILTINS {
        let m = Metric::cached(&g, builtin(name));
        let mut search = Search::new(&g);
        // Today's network: the estate is closed, and nothing starts inside it.
        let today = search.route(&g, &m, &outside, &beyond).unwrap();
        assert!(!uses(&today, 4) && !uses(&today, 5), "{name}");
        assert!(search.route(&g, &m, &inside, &beyond).is_none(), "{name}");
        // A leg with neither end inside keeps out, Alleycat apart.
        let leg = m.with_rider_view(View::leg(&m, outside.edge, beyond.edge));
        let through = search.route(&g, &leg, &outside, &beyond).unwrap();
        if name == "scofflaw" {
            assert!(uses(&through, 4) && uses(&through, 5), "Alleycat goes through");
            assert!(through.weight < today.weight);
        } else {
            assert_eq!(through.des, today.des, "{name}: through traffic keeps out");
            close(through.weight as f64, today.weight as f64, name);
        }
        // An end inside opens its whole area, both ways along it.
        let leg = m.with_rider_view(View::leg(&m, inside.edge, beyond.edge));
        let out = search.route(&g, &leg, &inside, &beyond).unwrap();
        assert!(uses(&out, 5), "{name}: out by the private street");
        let leg = m.with_rider_view(View::leg(&m, beyond.edge, inside.edge));
        let back = search.route(&g, &leg, &beyond, &inside).unwrap();
        assert!(uses(&back, 5), "{name}: in by the private street");
        // Nothing of one leg's areas stays with the shared weights.
        assert_eq!(search.route(&g, &m, &outside, &beyond).unwrap().des, today.des);
        assert!(!m.usable(8) && !m.usable(10) && m.rider_view().is_none());
        // Time is the opened street's own.
        let route = sidewinder_core::route::assemble(&g, &leg, &back, &beyond, &inside);
        assert!(route.time.is_finite() && route.distance > 0.0, "{name}");
    }
}

#[test]
fn a_mode_closed_by_its_own_tag_stays_closed() {
    // bicycle=no on a private street: the build marks it ends-only on foot only.
    let mut g = estate(true);
    private(&mut g, &[4, 5], &[[4, 1], [5, 1]], RIDER_FOOT);
    let (inside, beyond) = (at(&g, 4, 0.5), at(&g, 3, 0.95));
    let bike = Metric::cached(&g, builtin("safer"));
    let leg = bike.with_rider_view(View::leg(&bike, inside.edge, beyond.edge));
    assert!(!leg.usable(8) && !leg.usable(9) && !leg.usable(10), "closed to bikes");
    assert!(Search::new(&g).route(&g, &leg, &inside, &beyond).is_none());
    let walk = Metric::cached(&g, builtin("walk-chill"));
    let leg = walk.with_rider_view(View::leg(&walk, inside.edge, beyond.edge));
    assert!(uses(&Search::new(&g).route(&g, &leg, &inside, &beyond).unwrap(), 5));
}

#[test]
fn alleycat_says_where_it_uses_a_private_street() {
    let g = estate(false);
    let public = estate(true);
    let m = Metric::cached(&g, builtin("scofflaw"));
    assert!(m.liberties(10).is_empty(), "closed under today's rules");
    // Through an estate neither end is in: the liberty, and its price.
    let through = m.with_rider_view(View::leg(&m, 0, 3));
    assert_eq!(through.liberties(10), vec![Liberty::Private]);
    assert!(through.liberties(0).is_empty(), "public streets use none");
    assert!(through.weight(10) > Metric::cached(&public, builtin("scofflaw")).weight(10));
    // In its own leg's area, as any route there: no liberty, a street's price.
    let home = m.with_rider_view(View::leg(&m, 5, 3));
    assert!(home.liberties(10).is_empty());
    close(
        home.weight(10) as f64,
        Metric::cached(&public, builtin("scofflaw")).weight(10) as f64,
        "Alleycat at home",
    );
    // An ordinary profile at a trip's end uses it with no liberty's price.
    let calm = Metric::cached(&g, builtin("safer")).with_rider_view(View::everywhere());
    let plain = Metric::cached(&public, builtin("safer"));
    close(calm.weight(10) as f64, plain.weight(10) as f64, "Calm prices the street as a street");
}

/// Public streets e0 (west) and e3 (east) either side of two private gates
/// (at 1 and 3) round public e1-e2, which only the gates reach; a long
/// public way round, e4-e6.
fn two_gates() -> Graph {
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [40_000, 0], [0, 100_000], [40_000, 100_000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4), (0, 5), (5, 6), (6, 4)] {
        n.edge(a, b);
    }
    for v in [1, 3] {
        n.flags[v] = N_BARRIER | N_BLOCKS_BIKE | N_BLOCKS_FOOT | N_PRIVATE_BIKE | N_PRIVATE_FOOT;
    }
    let mut g = n.build();
    private(&mut g, &[], &[[1, 1], [2, 1]], 0);
    g
}

#[test]
fn alleycat_through_two_private_gates_says_so() {
    let g = two_gates();
    let (west, east) = (at(&g, 0, 0.5), at(&g, 3, 0.5));
    let calm = Metric::cached(&g, builtin("safer"));
    let round = Search::new(&g).route(&g, &calm, &west, &east).unwrap();
    assert!(!uses(&round, 1) && !uses(&round, 2), "Calm keeps out");
    let m = Metric::cached(&g, builtin("scofflaw"));
    let leg = m.with_rider_view(View::for_leg(&m, west.edge, east.edge).unwrap());
    let found = Search::new(&g).route(&g, &leg, &west, &east).unwrap();
    assert!(uses(&found, 1) && uses(&found, 2), "Alleycat through the gates");
    // The public streets behind the gates are a liberty here, no other route's.
    for de in [2, 4] {
        assert_eq!(leg.liberties(de), vec![Liberty::Private]);
    }
    assert!(leg.liberties(0).is_empty() && leg.liberties(6).is_empty(), "the trip's own streets");
    // Listed, and priced as listed: dearer than the same street to Alleycat at home.
    for de in [2, 3, 4, 5] {
        assert!(leg.weight(de) > m.weight(de), "{de}: the liberty's price");
        assert!(leg.min_per_m * g.edge_len[(de >> 1) as usize] <= leg.weight(de), "{de}: the bound holds");
    }
    assert_eq!(leg.weight(0), m.weight(0), "public streets outside are as they were");
    // A trip that ends behind the gates passes them as any route does.
    let inside = at(&g, 2, 0.5);
    let leg = m.with_rider_view(View::for_leg(&m, west.edge, inside.edge).unwrap());
    assert!(leg.liberties(2).is_empty() && leg.liberties(4).is_empty());
    assert_eq!((leg.weight(2), leg.weight(4)), (m.weight(2), m.weight(4)), "at home: a street's price");
    // Other profiles' weights don't read areas at all.
    let calm = Metric::cached(&g, builtin("safer"));
    let calm_leg = calm.with_rider_view(View::leg(&calm, west.edge, east.edge));
    assert_eq!(calm_leg.weight(2), calm.weight(2));
}

#[test]
fn alleycats_bound_holds_on_a_private_street_it_rides_but_would_push_at_home() {
    // The review's case: residential, bicycle=private, vehicle=private. Kept
    // at walking pace (4 km/h, vehicle=private), ridden at 18 km/h (its
    // riding speed), on the estate's two private streets.
    let mut n = Network::new(&[[0, 0], [0, 100_000], [10_000, 0], [20_000, 0], [20_000, 100_000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 4), (4, 3), (0, 2), (2, 3)] {
        n.edge(a, b);
    }
    for s in &mut n.streets[4..] {
        s.way.bike_speed_fwd = 4.0;
        s.way.bike_speed_bwd = 4.0;
        s.riding_speed = Some((18.0, 18.0));
    }
    // The public detours at walking pace too, so the map's own bound can't
    // hide the private streets' (the second review's point).
    for s in &mut n.streets[..4] {
        s.way.bike_speed_fwd = 4.0;
        s.way.bike_speed_bwd = 4.0;
    }
    let mut g = n.build();
    private(&mut g, &[4, 5], &[[4, 1], [5, 1]], RIDER_BIKE | RIDER_FOOT);
    let m = Metric::cached(&g, builtin("scofflaw"));
    let through = m.with_rider_view(View::leg(&m, 0, 3));
    let home = m.with_rider_view(View::leg(&m, 4, 3));
    for de in [8, 9, 10, 11] {
        let len = g.edge_len[(de >> 1) as usize];
        for (name, view) in [("through", &through), ("home", &home)] {
            assert!(view.weight(de).is_finite(), "{name} {de}");
            assert!(
                view.min_per_m * len <= view.weight(de),
                "{name} {de}: bound {} over {}",
                view.min_per_m * len,
                view.weight(de)
            );
            assert!(
                through.min_per_m * len <= view.weight(de) && home.min_per_m * len <= view.weight(de),
                "{name} {de}: either view's bound"
            );
        }
        // At home it rides at its riding speed, unpriced: cheaper than through.
        assert!(home.weight(de) < through.weight(de), "{de}");
        close(home.seconds(de) as f64, through.seconds(de) as f64, "the same riding speed");
        close(home.seconds(de) as f64, (len / (18.0 / 3.6)) as f64, "18 km/h, not 4");
    }
    assert!(through.min_per_m < m.min_per_m, "the private streets set the views' bound");
}

#[test]
fn a_bike_pushes_against_a_private_one_way_where_walkers_may_go() {
    // e5 (B-T) one-way eastbound for bikes, two-way on foot.
    let one_way = |modes| {
        let mut n = Network::new(&[[0, 0], [0, 100_000], [10_000, 0], [20_000, 0], [20_000, 100_000]]);
        for (a, b) in [(0, 1), (1, 2), (2, 4), (4, 3), (0, 2), (2, 3)] {
            n.edge(a, b);
        }
        n.streets[5].way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_FOOT;
        let mut g = n.build();
        private(&mut g, &[4, 5], &[[4, 1], [5, 1]], modes);
        g
    };
    for name in ["safer", "direct", "explore", "scofflaw"] {
        // Open on foot too: back up it, pushing, as on a public one-way.
        let g = one_way(RIDER_BIKE | RIDER_FOOT);
        let m = Metric::cached(&g, builtin(name));
        let leg = m.with_rider_view(View::leg(&m, 4, 3));
        assert!(leg.weight(10).is_finite() && leg.weight(11).is_finite(), "{name}");
        assert!(leg.weight(11) > leg.weight(10), "{name}: pushing costs more");
        let (beyond, inside) = (at(&g, 3, 0.95), at(&g, 4, 0.5));
        let back = Search::new(&g).route(&g, &m.with_rider_view(View::leg(&m, 3, 4)), &beyond, &inside).unwrap();
        assert!(uses(&back, 5), "{name}: back the short way, walking");
        if name == "scofflaw" {
            continue; // Alleycat rides a quiet one-way the wrong way anyway.
        }
        // foot=no: no walking it, as on a public street.
        let g = one_way(RIDER_BIKE);
        let m = Metric::cached(&g, builtin(name));
        let leg = m.with_rider_view(View::leg(&m, 4, 3));
        assert!(leg.weight(10).is_finite() && !leg.weight(11).is_finite(), "{name}");
    }
}

/// A public stretch e0 from 0 to a gate at 1; behind it, public e1 and e2
/// (1-2-3) reach nothing else: an enclosed piece. A public way round, e3
/// 0-4 and e4 4-3, makes the gate one across a through street instead.
fn gated(through: bool) -> Graph {
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0], [30_000, 0], [15_000, 30_000]]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(2, 3);
    if through {
        n.edge(0, 4);
        n.edge(4, 3);
    }
    n.flags[1] = N_BARRIER | N_BLOCKS_BIKE | N_BLOCKS_FOOT | N_PRIVATE_BIKE | N_PRIVATE_FOOT;
    let mut g = n.build();
    // As the build finds them: enclosed only without the way round.
    private(&mut g, &[], if through { &[] } else { &[[1, 1], [2, 1]] }, 0);
    g
}

#[test]
fn a_private_gate_opens_into_what_it_encloses_and_not_across_a_through_street() {
    for name in BUILTINS {
        // Behind the gate: reached only by a trip that ends there.
        let g = gated(false);
        let m = Metric::cached(&g, builtin(name));
        let (outside, inside) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
        let mut search = Search::new(&g);
        assert!(search.route(&g, &m, &outside, &inside).is_none(), "{name}: closed today");
        let leg = m.with_rider_view(View::leg(&m, outside.edge, inside.edge));
        assert!(uses(&search.route(&g, &leg, &outside, &inside).unwrap(), 1), "{name}");
        let leg = m.with_rider_view(View::leg(&m, inside.edge, outside.edge));
        assert!(search.route(&g, &leg, &inside, &outside).is_some(), "{name}: and out again");
        // Across a through street: no area, so it stays closed to every trip.
        let g = gated(true);
        let m = Metric::cached(&g, builtin(name));
        let (a, b) = (at(&g, 0, 0.5), at(&g, 1, 0.5));
        let round = Search::new(&g).route(&g, &m, &a, &b).unwrap();
        for view in [View::leg(&m, a.edge, b.edge), View::everywhere()] {
            let leg = m.with_rider_view(view);
            assert_eq!(Search::new(&g).route(&g, &leg, &a, &b).unwrap().des, round.des, "{name}: still round");
        }
    }
}

/// The hierarchy's weights are customized on the opened network (#87,
/// milestone 2; the 1b review's first finding): a way through a private
/// gate has a finite weight, least turns and all, so a trip that ends
/// behind one keeps a finite estimate and its best route.
#[test]
fn the_hierarchy_customizes_through_a_private_gate() {
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams, weights};
    use sidewinder_core::search::potential::Query;
    use std::sync::Arc;
    let g = gated(false);
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let topology = Arc::new(hierarchy::junction_hierarchy(&j, &order).unwrap());
    let (outside, inside) = (at(&g, 0, 0.5), at(&g, 2, 0.5));
    for name in ["safer", "direct", "explore", "walk-chill", "walk-direct", "walk-explore"] {
        let profile = weights::Profile::of(&g, name, &builtin(name));
        assert!(profile.opened, "{name}");
        // e0 forward arrives at the gate.
        let w = customize::direction_weights(&profile.metric(&g), profile.least_turn);
        assert!(w[0].is_finite(), "{name}: into the gate");
        if profile.least_turn {
            let closed = customize::direction_weights(&Metric::lazy(&g, profile.params.clone()), true);
            assert!(!closed[0].is_finite(), "{name}: shut on today's network");
        }
        let pots = Arc::new(Potentials::customize(topology.clone(), &j, &w, Encoding::U16));
        let mut query = Query::default();
        // A finish on e2 is reached at its near end, junction 2, past the gate.
        query.prepare(&pots, &[(2, 0.0)]);
        assert!(query.get(&pots, 0).is_finite(), "{name}: a way on from outside");
        let m = Metric::cached(&g, builtin(name));
        let leg = m.with_rider_view(View::leg(&m, outside.edge, inside.edge));
        let mut with = leg.clone();
        with.potential = Some(hierarchy::Estimate::exact(pots));
        let mut search = Search::new(&g);
        let expected = search.route(&g, &leg, &outside, &inside).unwrap();
        let found = search.route(&g, &with, &outside, &inside).expect("the potential keeps the way in");
        close(found.weight as f64, expected.weight as f64, name);
    }
}

/// A street grid big enough to snap to, with a private cul-de-sac off its
/// corner: e_last runs from junction 0 out to a house far from the grid.
fn grid_with_estate() -> (Graph, u32) {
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
    assert!(n.streets.len() >= MIN_NETWORK_EDGES as usize);
    let house = (side * side) as u32;
    n.edge(0, house);
    let mut g = n.build();
    let e = g.n_edges() as u32 - 1;
    private(&mut g, &[e], &[[e, 1]], RIDER_BIKE | RIDER_FOOT);
    (g, e)
}

#[test]
fn a_point_inside_a_gate_snaps_to_its_street_and_a_waypoint_there_ends_both_legs() {
    let (g, e) = grid_with_estate();
    let snapper = Snapper::new(&g);
    let house = at(&g, e, 0.9).point;
    for name in BUILTINS {
        let m = Metric::cached(&g, builtin(name));
        // Today's rules snap to the grid; the opened view to the private street.
        assert_ne!(snapper.snap(&g, &m, house, 500.0).unwrap().edge, e, "{name}");
        let opened = m.with_rider_view(View::everywhere());
        assert_eq!(snapper.snap(&g, &opened, house, 500.0).unwrap().edge, e, "{name}");
        // The planner as the server runs it: in by the street, and out again.
        let mut p = Planner::new(&g, &m, &snapper).with_rider_ends(true);
        let far = at(&g, 100, 0.5).point;
        let into = p.plan_capped(far, house).unwrap();
        assert!(into.pieces.iter().any(|piece| piece.de >> 1 == e), "{name}: ends inside");
        assert!(p.leg.is_some());
        let out = p.plan_capped(house, far).unwrap();
        assert!(out.pieces.iter().any(|piece| piece.de >> 1 == e), "{name}: starts inside");
        // Off, the same map plans as today.
        let mut off = Planner::new(&g, &m, &snapper);
        assert!(!off.plan_capped(far, house).unwrap().pieces.iter().any(|piece| piece.de >> 1 == e));
        assert!(off.leg.is_none());
    }
}

#[test]
fn landmarks_on_the_opened_network_bound_the_rule_alleycat_and_todays_network() {
    let old = estate(false);
    for name in BUILTINS {
        let p = builtin(name);
        let path = std::env::temp_dir().join(format!("sidewinder-private-{name}-{}.alt", std::process::id()));
        let m = Metric::cached(&old, p.clone());
        let opened = m.with_rider_view(View::everywhere());
        let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&old)).unwrap();
        builder.add(&old, &opened, 5).unwrap();
        builder.mark_rider_ends();
        builder.finish().unwrap();
        let loaded = landmarks::load_all(&path, &old).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.rider_ends, Some(rider_ends::RULES));
        assert_eq!(rider_ends::rule(&old, rider_ends::Marks::landmarks(loaded.rider_ends)), Ok(true));
        let bounded = Metric::cached(&old, p).with_landmarks(&loaded.sets);
        assert!(bounded.alt.is_some(), "{name}: the set is picked as any is");
        for (a, b) in [(4, 5), (4, 3), (0, 3), (3, 4), (0, 5)] {
            let (src, dst) = (at(&old, a, 0.5), at(&old, b, 0.6));
            // Under the rule (Alleycat: anywhere), and today's network (an older binary).
            for (exact, fast) in [
                (m.with_rider_view(View::leg(&m, a, b)), bounded.with_rider_view(View::leg(&bounded, a, b))),
                (m.clone(), bounded.clone()),
            ] {
                let want = Search::new(&old).route(&old, &exact, &src, &dst);
                let got = Search::new(&old).route(&old, &fast, &src, &dst);
                assert_eq!(want.is_some(), got.is_some(), "{name}: {a} -> {b}");
                if let (Some(want), Some(got)) = (want, got) {
                    close(got.weight as f64, want.weight as f64, name);
                }
            }
        }
    }
}

#[test]
fn an_unmarked_map_or_landmark_file_keeps_todays_rules() {
    // An older map: no facts, no rule, whatever its landmarks say.
    let open = estate(true);
    assert_eq!(rider_ends::rule(&open, rider_ends::Marks::landmarks(Some(rider_ends::RULES))), Ok(false));
    let m = Metric::cached(&open, builtin("safer"));
    assert!(m.with_rider_view(View::everywhere()).rider_view().is_none());
    let snapper = Snapper::new(&open);
    assert!(!Planner::new(&open, &m, &snapper).with_rider_ends(true).rider_ends);
    // A map with the facts but landmarks without the mark: off, with a reason.
    let g = estate(false);
    assert!(rider_ends::rule(&g, rider_ends::Marks::landmarks(None)).is_err());
    assert!(rider_ends::rule(&g, rider_ends::Marks::landmarks(Some(rider_ends::RULES + 1))).is_err());
    let path = std::env::temp_dir().join(format!("sidewinder-private-unmarked-{}.alt", std::process::id()));
    let calm = Metric::cached(&g, builtin("safer"));
    let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&g)).unwrap();
    builder.add(&g, &calm, 5).unwrap();
    builder.finish().unwrap();
    let loaded = landmarks::load_all(&path, &g).unwrap();
    assert_eq!(loaded.rider_ends, None);
    assert_eq!(landmarks::rider_ends_mark(&path), None);
    std::fs::remove_file(&path).unwrap();
    assert!(rider_ends::rule(&g, rider_ends::Marks::landmarks(loaded.rider_ends)).is_err());
}

#[test]
fn the_rule_reads_the_hierarchys_mark_and_every_landmark_file_served() {
    use rider_ends::{Marks, RULES};
    let g = estate(false);
    let marks = |landmarks, hierarchy| rider_ends::rule(&g, Marks { landmarks, hierarchy });
    // The hierarchy's mark alone is enough, with no landmark file at all.
    assert_eq!(marks(None, Some(RULES)), Ok(true));
    assert_eq!(marks(Some(Some(RULES)), Some(RULES)), Ok(true));
    assert_eq!(marks(Some(Some(RULES)), None), Ok(true));
    // A landmark file served without the mark, or under another rule, keeps
    // them closed even beside a marked hierarchy: a model the hierarchy
    // doesn't bound would take that file's estimate.
    assert!(marks(Some(None), Some(RULES)).is_err());
    assert!(marks(Some(Some(RULES + 1)), Some(RULES)).is_err());
    // Weights under another rule, or nothing that says: closed.
    assert!(marks(None, Some(RULES + 1)).is_err());
    assert!(marks(Some(Some(RULES)), Some(RULES + 1)).is_err());
    assert!(marks(None, None).is_err());
    // `Marks::landmarks` is a served file: an unmarked one is `Some(None)`.
    assert_eq!(
        Marks::landmarks(None),
        Marks {
            landmarks: Some(None),
            hierarchy: None
        }
    );
}

#[test]
fn an_ends_only_estate_can_invalidate_todays_rider_landmarks() {
    // Why sets are worked out on the opened network: today's tables bound
    // today's network, and an opened estate shortcuts their detours.
    let old = estate(false);
    for name in BUILTINS {
        let p = builtin(name);
        let path = std::env::temp_dir().join(format!("sidewinder-private-control-{name}-{}.alt", std::process::id()));
        let mut builder = landmarks::Builder::new_l03(&path, 1, landmarks::stamp_of(&old)).unwrap();
        builder.add(&old, &Metric::cached(&old, p.clone()), 5).unwrap();
        builder.finish().unwrap();
        let stale = landmarks::load(&path, &old).unwrap();
        std::fs::remove_file(path).unwrap();
        let m = Metric::cached(&old, p);
        let (src, dst) = (at(&old, 4, 0.0), at(&old, 5, 0.5));
        let leg = m.with_rider_view(View::leg(&m, src.edge, dst.edge));
        let exact = Search::new(&old).route(&old, &leg, &src, &dst).unwrap();
        let lm = &stale[0];
        let active = lm.active_count(0, 2, 5);
        let bound = lm.bound(0, 2, &active).min(lm.bound(0, 3, &active));
        assert!(bound > exact.weight * 2.0, "{name}: stale bound {bound}, allowed route {}", exact.weight);
    }
}
