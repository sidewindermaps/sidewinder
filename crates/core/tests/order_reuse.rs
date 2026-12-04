//! Reusing a region's junction order between builds (#87, 7f;
//! `hierarchy::reuse`): a reused order gives the routes a fresh one does,
//! keeps the junctions it knows in their order and puts new ones below
//! their neighbours; the rules fall back to a fresh order; and a missing or
//! damaged saved order means a fresh one.
use sidewinder_core::test_support as support;

use sidewinder_core::graph::{Graph, NONE};
use sidewinder_core::hierarchy::reuse::{self, Rules};
use sidewinder_core::hierarchy::{self, Junctions, OrderParams};
use std::collections::HashMap;
use std::path::PathBuf;
use support::Network;

struct Random(u32);

impl Random {
    fn next(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % n
    }
}

/// A town as OSM sees it: nodes by id, and streets between them.
#[derive(Clone)]
struct Town {
    nodes: Vec<(i64, [i32; 2])>,
    streets: Vec<(i64, i64)>,
}

/// A jittered grid with some streets missing and some diagonals.
fn town(seed: u32, side: i32) -> Town {
    let mut rng = Random(seed);
    let mut nodes = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let id = 1000 + i64::from(y * side + x) * 7;
            nodes.push((
                id,
                [-900_000_000 + x * 4000 + rng.next(900) as i32, 380_000_000 + y * 3000 + rng.next(900) as i32],
            ));
        }
    }
    let id = |x: i32, y: i32| 1000 + i64::from(y * side + x) * 7;
    let mut streets = Vec::new();
    for y in 0..side {
        for x in 0..side {
            if x + 1 < side && rng.next(10) < 8 {
                streets.push((id(x, y), id(x + 1, y)));
            }
            if y + 1 < side && rng.next(10) < 8 {
                streets.push((id(x, y), id(x, y + 1)));
            }
            if x + 1 < side && y + 1 < side && rng.next(10) == 0 {
                streets.push((id(x, y), id(x + 1, y + 1)));
            }
        }
    }
    Town { nodes, streets }
}

/// A few days of mapping: streets gone, streets split by a new junction,
/// new dead ends and branches, junctions gone, and a new way of new
/// junctions between two far ones.
fn changed(t: &Town, seed: u32) -> Town {
    let mut rng = Random(seed);
    let at: HashMap<i64, [i32; 2]> = t.nodes.iter().copied().collect();
    let mut next = 5_000_000i64;
    let mut new_id = || {
        next += 3;
        next
    };
    // Not the new way's ends (below).
    let gone: Vec<i64> = (0..3).map(|_| t.nodes[2 + rng.next(t.nodes.len() as u32 - 4) as usize].0).collect();
    let mut nodes: Vec<(i64, [i32; 2])> = t.nodes.iter().copied().filter(|(id, _)| !gone.contains(id)).collect();
    let mut streets = Vec::new();
    for &(a, b) in &t.streets {
        if gone.contains(&a) || gone.contains(&b) || rng.next(20) == 0 {
            continue;
        }
        if rng.next(15) == 0 {
            let (pa, pb) = (at[&a], at[&b]);
            let m = new_id();
            nodes.push((m, [(pa[0] + pb[0]) / 2, (pa[1] + pb[1]) / 2]));
            streets.push((a, m));
            streets.push((m, b));
        } else {
            streets.push((a, b));
        }
    }
    for _ in 0..6 {
        let (v, p) = t.nodes[rng.next(t.nodes.len() as u32) as usize];
        if gone.contains(&v) {
            continue;
        }
        let a = new_id();
        nodes.push((a, [p[0] + 700, p[1] + 1100]));
        streets.push((v, a));
        if rng.next(2) == 0 {
            let b = new_id();
            nodes.push((b, [p[0] + 1400, p[1] + 1900]));
            streets.push((a, b));
        }
    }
    // A new way across the town, its three junctions new.
    let (from, to) = (t.nodes[1], t.nodes[t.nodes.len() - 2]);
    let mut prev = from.0;
    for k in 1..=3 {
        let m = new_id();
        nodes.push((m, [from.1[0] + (to.1[0] - from.1[0]) * k / 4 + 300, from.1[1] + (to.1[1] - from.1[1]) * k / 4]));
        streets.push((prev, m));
        prev = m;
    }
    streets.push((prev, to.0));
    Town { nodes, streets }
}

/// The town's graph, its junctions numbered in a shuffled order (as a
/// build renumbers them when junctions come and go), with their OSM ids.
fn graph(t: &Town, seed: u32) -> Graph {
    let mut rng = Random(seed);
    let mut nodes = t.nodes.clone();
    for i in (1..nodes.len()).rev() {
        nodes.swap(i, rng.next(i as u32 + 1) as usize);
    }
    let index: HashMap<i64, u32> = nodes.iter().enumerate().map(|(i, (id, _))| (*id, i as u32)).collect();
    let coords: Vec<[i32; 2]> = nodes.iter().map(|n| n.1).collect();
    let mut n = Network::new(&coords);
    for (a, b) in &t.streets {
        n.edge(index[a], index[b]);
    }
    let mut g = n.build();
    g.node_osm = Box::leak(nodes.iter().map(|n| n.0).collect::<Vec<_>>().into_boxed_slice());
    g
}

fn params() -> OrderParams {
    OrderParams {
        leaf: 8,
        ..OrderParams::default()
    }
}

const DAY: i64 = 86400;

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("sidewinder-order-{name}-{}", std::process::id()))
}

/// Day 0's fresh order, saved; returns the path.
fn saved_day0(g0: &Graph, name: &str) -> PathBuf {
    let j = Junctions::of(g0);
    let made = reuse::ordered(&j, g0.node_osm, Some(10 * DAY), Err("first build".into()), &Rules::default(), &params()).unwrap();
    assert!(!made.reused);
    assert_eq!(made.order, hierarchy::junction_order(&j, &params()), "a fresh order is junction_order's");
    let path = temp(name);
    reuse::write(&path, g0.node_osm, &made.order, &made.hierarchy.parent, &params(), &made.fresh, made.reuses).unwrap();
    path
}

/// Loose enough that the small towns' orders are reused.
fn loose() -> Rules {
    Rules {
        tolerance: 1.0,
        max_new_share: 0.5,
        ..Rules::default()
    }
}

/// The longest strictly rising subsequence's length (patience sorting).
fn longest_rising(xs: &[usize]) -> usize {
    let mut tops: Vec<usize> = Vec::new();
    for &x in xs {
        let i = tops.partition_point(|&t| t < x);
        if i == tops.len() {
            tops.push(x);
        } else {
            tops[i] = x;
        }
    }
    tops.len()
}

#[test]
fn a_reused_order_keeps_every_route() {
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::search::Search;
    use std::sync::Arc;
    for seed in 1..=4u32 {
        let t0 = town(seed * 7919, 9 + seed as i32);
        let t1 = changed(&t0, seed * 104_729);
        let (g0, g1) = (graph(&t0, seed), graph(&t1, seed + 99));
        let path = saved_day0(&g0, &format!("routes-{seed}"));
        let saved = reuse::load(Some(&path), false).unwrap();
        let old_rank: HashMap<i64, usize> = saved.osm.iter().enumerate().map(|(r, &id)| (id, r)).collect();
        let j = Junctions::of(&g1);
        let made = reuse::ordered(&j, g1.node_osm, Some(11 * DAY), Ok(saved), &loose(), &params()).unwrap();
        assert!(made.reused, "town {seed}: {}", made.report);
        assert_eq!(made.reuses, 1);
        let r = &made.report;
        assert!(r["new"].as_u64().unwrap() > 0 && r["dropped"].as_u64().unwrap() > 0, "{r}");
        // Known junctions keep their saved order, but for the few moved up to
        // a separator: taking them out leaves the rest in order.
        let mut rank = vec![NONE; g1.n_nodes()];
        for (h, &v) in made.order.iter().enumerate() {
            rank[v as usize] = h as u32;
        }
        let known: Vec<usize> = made.order.iter().filter_map(|&v| old_rank.get(&g1.node_osm[v as usize]).copied()).collect();
        let moved = r["moved"].as_u64().unwrap() as usize;
        assert!(
            known.len() - longest_rising(&known) <= moved,
            "town {seed}: known junctions out of their saved order"
        );
        // A new junction whose only known neighbour is one junction (a dead
        // end, a branch) is below it.
        for v in 0..g1.n_nodes() as u32 {
            if old_rank.contains_key(&g1.node_osm[v as usize]) || g1.out_arcs(v).len() != 1 {
                continue;
            }
            let w = g1.head(g1.out_arcs(v)[0]);
            if old_rank.contains_key(&g1.node_osm[w as usize]) {
                assert!(rank[v as usize] < rank[w as usize], "town {seed}: dead end {v} above its known neighbour {w}");
            }
        }
        // The routes: the same with either order's potentials as without one.
        let fresh = Arc::new(hierarchy::junction_hierarchy(&j, &hierarchy::junction_order(&j, &params())).unwrap());
        let reused = Arc::new(made.hierarchy);
        assert_ne!(fresh.id(), reused.id(), "town {seed}: the reused order should differ from a fresh one");
        let mut rng = Random(seed * 31 + 7);
        let queries: Vec<_> = (0..40)
            .map(|_| {
                let e = g1.n_edges() as u32;
                (
                    support::at(&g1, rng.next(e), rng.next(11) as f64 / 10.0),
                    support::at(&g1, rng.next(e), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let (mut plain, mut with) = (Search::new(&g1), Search::new(&g1));
        for model in ["safer", "direct", "walk-direct"] {
            let m = Metric::cached(&g1, Params::builtin(model, None).unwrap());
            let w = customize::direction_weights(&Metric::lazy(&g1, m.p.clone()), false);
            for topology in [&fresh, &reused] {
                let mut pm = m.clone();
                pm.potential = Some(hierarchy::Estimate::exact(Arc::new(Potentials::customize(
                    topology.clone(),
                    &j,
                    &w,
                    Encoding::U16,
                ))));
                for (src, dst) in &queries {
                    let expected = plain.route(&g1, &m, src, dst);
                    let found = with.route(&g1, &pm, src, dst);
                    let context = format!("town {seed}, {model}, {}:{} -> {}:{}", src.edge, src.frac, dst.edge, dst.frac);
                    assert_eq!(found.is_some(), expected.is_some(), "{context}");
                    if let (Some(found), Some(expected)) = (found, expected) {
                        support::close(f64::from(found.weight), f64::from(expected.weight), &context);
                    }
                }
            }
        }
        // Saved again, it carries day 0's fresh record and one reuse.
        reuse::write(&path, g1.node_osm, &made.order, &reused.parent, &params(), &made.fresh, made.reuses).unwrap();
        let again = reuse::read(&path).unwrap();
        assert_eq!((again.reuses, again.fresh.built_at), (1, 10 * DAY));
        std::fs::remove_file(&path).unwrap();
    }
}

/// The map unchanged but renumbered: the reused order is the saved one,
/// junction for junction, and makes the same hierarchy.
#[test]
fn an_unchanged_map_reuses_its_order_exactly() {
    let t = town(4242, 12);
    let (g0, g1) = (graph(&t, 1), graph(&t, 2));
    let path = saved_day0(&g0, "unchanged");
    let j = Junctions::of(&g1);
    let made = reuse::ordered(&j, g1.node_osm, Some(11 * DAY), reuse::load(Some(&path), false), &Rules::default(), &params()).unwrap();
    assert!(made.reused, "{}", made.report);
    let j0 = Junctions::of(&g0);
    let order0 = hierarchy::junction_order(&j0, &params());
    let ids = |g: &Graph, order: &[u32]| order.iter().map(|&v| g.node_osm[v as usize]).collect::<Vec<_>>();
    assert_eq!(ids(&g1, &made.order), ids(&g0, &order0));
    let fresh = hierarchy::junction_hierarchy(&j0, &order0).unwrap();
    assert_eq!(made.hierarchy.n_arcs(), fresh.n_arcs());
    assert_eq!(made.hierarchy.depth(), fresh.depth());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn the_rules_fall_back_to_a_fresh_order() {
    let t0 = town(17, 12);
    let t1 = changed(&t0, 23);
    let (g0, g1) = (graph(&t0, 3), graph(&t1, 4));
    let path = saved_day0(&g0, "rules");
    let j = Junctions::of(&g1);
    let fresh_id = hierarchy::junction_hierarchy(&j, &hierarchy::junction_order(&j, &params())).unwrap().id();
    let run = |built_at: Option<i64>, rules: Rules, p: OrderParams| {
        let made = reuse::ordered(&j, g1.node_osm, built_at, reuse::load(Some(&path), false), &rules, &p).unwrap();
        (
            made.reused,
            made.report["reason"].as_str().unwrap_or_default().to_string(),
            made.hierarchy.id(),
            made.reuses,
        )
    };
    let (reused, _, _, reuses) = run(Some(11 * DAY), loose(), params());
    assert!(reused && reuses == 1);
    let cases = [
        (Some(17 * DAY), loose(), "days old"),
        (Some(9 * DAY), loose(), "newer than this one"),
        (None, loose(), "build time"),
        (Some(11 * DAY), Rules { max_new_share: 0.0, ..loose() }, "are new"),
        (Some(11 * DAY), Rules { tolerance: -0.5, ..loose() }, "a fresh order over"),
    ];
    for (built_at, rules, why) in cases {
        let (reused, reason, id, reuses) = run(built_at, rules, params());
        assert!(!reused && reason.contains(why), "{why}: {reason}");
        assert_eq!((id.as_str(), reuses), (fresh_id.as_str(), 0), "{why}: a fresh order");
    }
    let (reused, reason, _, _) = run(Some(11 * DAY), loose(), OrderParams { leaf: 16, ..params() });
    assert!(!reused && reason.contains("leaf"), "{reason}");
    // Too many new junctions is refused before anything is placed.
    let made = reuse::ordered(
        &j,
        g1.node_osm,
        Some(11 * DAY),
        reuse::load(Some(&path), false),
        &Rules { max_new_share: 0.0, ..loose() },
        &params(),
    )
    .unwrap();
    assert!(made.report["tried"]["new"].as_u64().unwrap() > 0, "{}", made.report);
    assert!(
        made.report["tried"].get("new_pieces").is_none(),
        "placed before the share was checked: {}",
        made.report
    );
    // Another version of the ordering code: its meta says so, and the rest
    // of the file is sound.
    let bytes = std::fs::read(&path).unwrap();
    let from = format!("\"order_version\":{}", reuse::ORDER_VERSION);
    let to = format!("\"order_version\":{}", reuse::ORDER_VERSION + 1);
    let at = bytes.windows(from.len()).position(|w| w == from.as_bytes()).expect("the meta's order_version");
    assert_eq!(from.len(), to.len());
    let mut other = bytes.clone();
    other[at..at + to.len()].copy_from_slice(to.as_bytes());
    std::fs::write(&path, &other).unwrap();
    let (reused, reason, id, _) = run(Some(11 * DAY), loose(), params());
    assert!(!reused && reason.contains("ordering code version"), "{reason}");
    assert_eq!(id, fresh_id);
    std::fs::remove_file(&path).unwrap();
}

/// A reuse that fails on the way (here, OSM ids that don't fit the map)
/// orders afresh: the build never fails for it.
#[test]
fn a_failed_reuse_orders_afresh() {
    let t0 = town(31, 10);
    let t1 = changed(&t0, 37);
    let (g0, g1) = (graph(&t0, 6), graph(&t1, 7));
    let path = saved_day0(&g0, "failed");
    let j = Junctions::of(&g1);
    let fresh_id = hierarchy::junction_hierarchy(&j, &hierarchy::junction_order(&j, &params())).unwrap().id();
    let short = &g1.node_osm[..g1.n_nodes() - 1];
    let made = reuse::ordered(&j, short, Some(11 * DAY), reuse::load(Some(&path), false), &loose(), &params()).unwrap();
    let reason = made.report["reason"].as_str().unwrap_or_default();
    assert!(!made.reused && reason.contains("reusing the saved order failed"), "{reason}");
    assert_eq!((made.hierarchy.id(), made.reuses), (fresh_id, 0));
    // A saved order whose ranks don't fit its tree: refused by `place`, not a panic.
    let mut saved = reuse::load(Some(&path), false).unwrap();
    saved.parent.pop();
    let m = reuse::matched(g1.n_nodes(), g1.node_osm, &saved).unwrap();
    assert!(reuse::place(&j, m, &saved, &params()).is_err());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_missing_or_damaged_saved_order_means_a_fresh_one() {
    let t = town(99, 10);
    let g = graph(&t, 5);
    let j = Junctions::of(&g);
    let fresh_id = hierarchy::junction_hierarchy(&j, &hierarchy::junction_order(&j, &params())).unwrap().id();
    let path = saved_day0(&g, "damaged");
    let bytes = std::fs::read(&path).unwrap();
    assert!(reuse::load(Some(&path), false).is_ok());
    let check = |saved: Result<reuse::Saved, String>, why: &str| {
        let reason = saved.as_ref().err().cloned().unwrap_or_default();
        assert!(reason.contains(why), "{why}: {reason}");
        let made = reuse::ordered(&j, g.node_osm, Some(11 * DAY), saved, &Rules::default(), &params()).unwrap();
        assert!(!made.reused);
        assert_eq!(made.hierarchy.id(), fresh_id, "{why}");
    };
    check(reuse::load(None, false), "no saved order");
    check(reuse::load(Some(&path), true), "fresh order asked for");
    check(reuse::load(Some(&temp("nowhere")), false), "no saved order");
    // Not an order file, cut short, and an id changed.
    let damaged = temp("damaged-copy");
    std::fs::write(&damaged, b"not an order").unwrap();
    check(reuse::load(Some(&damaged), false), "unreadable");
    std::fs::write(&damaged, &bytes[..bytes.len() / 2]).unwrap();
    check(reuse::load(Some(&damaged), false), "unreadable");
    let mut flipped = bytes.clone();
    // The ids are the first section, from its cache-line aligned start.
    let table_end: usize = 16 + 2 * 32;
    let first = table_end.div_ceil(64) * 64;
    flipped[first + 3] ^= 0x40;
    std::fs::write(&damaged, &flipped).unwrap();
    check(reuse::load(Some(&damaged), false), "hash");
    std::fs::remove_file(&damaged).unwrap();
    std::fs::remove_file(&path).unwrap();
}
