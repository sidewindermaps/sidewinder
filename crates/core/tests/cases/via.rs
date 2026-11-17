use crate::support::{Network, at, close, plain};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph::Graph;
use sidewinder_core::landmarks;
use sidewinder_core::search::{Search, Snap};
use std::collections::{HashMap, HashSet};

fn install(g: &mut Graph, bans: &[Vec<u32>]) {
    let ex = sidewinder_core::via_bans::expand(bans, g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in ex.junctions {
        flags[v as usize] |= sidewinder_core::kinds::N_VIA_BAN;
    }
    g.node_flags = flags.leak();
    g.via_states = ex.states.leak();
    g.via_turns = ex.turns.leak();
    g.via_back = ex.back.leak();
    g.via_clones = ex.clones.leak();
}

/// Slow Dijkstra over the literal recent directions, without the compiled
/// prefix trie, sparse transitions, search heap, or A* bound.
fn reference(g: &Graph, m: &Metric, bans: &[Vec<u32>], src: &Snap, dst: &Snap) -> f64 {
    let keep = bans.iter().map(Vec::len).max().unwrap() - 1;
    let next = |history: &[u32], de| {
        let mut h = history.to_vec();
        h.push(de);
        if bans.iter().any(|b| h.ends_with(b)) {
            return None;
        }
        if h.len() > keep {
            h.remove(0);
        }
        Some(h)
    };
    let mut costs = HashMap::new();
    let mut done = HashSet::new();
    let mut best = f64::INFINITY;
    for (de, share) in [(src.edge * 2, 1.0 - src.frac), (src.edge * 2 + 1, src.frac)] {
        if m.usable(de) {
            costs.insert(vec![de], m.weight(de) as f64 * share);
        }
    }
    if src.edge == dst.edge {
        let de = src.edge * 2 + u32::from(dst.frac < src.frac);
        if m.usable(de) {
            best = m.weight(de) as f64 * (dst.frac - src.frac).abs();
        }
    }
    loop {
        let at = costs.iter().filter(|(h, _)| !done.contains(*h)).min_by(|a, b| a.1.total_cmp(b.1));
        let Some((history, &d)) = at else { break };
        if d >= best {
            break;
        }
        let history = history.clone();
        let de = *history.last().unwrap();
        done.insert(history.clone());
        for &arc in g.out_arcs(g.head(de)) {
            let Some(h) = next(&history, arc) else { continue };
            let t = m.turn(de, arc) as f64;
            let w = m.weight(arc) as f64;
            if !w.is_finite() || !t.is_finite() {
                continue;
            }
            if arc >> 1 == dst.edge {
                let share = if arc & 1 == 0 { dst.frac } else { 1.0 - dst.frac };
                best = best.min(d + t + w * share);
            }
            let c = costs.entry(h).or_insert(f64::INFINITY);
            *c = c.min(d + t + w);
        }
    }
    best
}

#[test]
fn overlapping_sequences_match_a_literal_history_search() {
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [4000, 0], [2000, 2000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4), (3, 5), (5, 1), (4, 5)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    let bans = vec![vec![0, 2, 4, 6], vec![2, 4, 8], vec![9, 5, 3], vec![6, 12, 10, 2]];
    install(&mut g, &bans);
    let path = std::env::temp_dir().join(format!("sidewinder-via-oracle-{}.alt", std::process::id()));
    let mut builder = landmarks::Builder::new(&path, 1).unwrap();
    builder.add(&g, &Metric::cached(&g, plain()), 4).unwrap();
    builder.finish().unwrap();
    let landmarks = landmarks::load(&path, &g).unwrap();
    std::fs::remove_file(path).unwrap();
    for mode in 0..4 {
        let m = if mode % 2 == 0 {
            Metric::cached(&g, plain())
        } else {
            Metric::lazy(&g, plain())
        };
        let m = if mode >= 2 { m.with_landmarks(&landmarks) } else { m };
        assert_eq!(m.alt.is_some(), mode >= 2);
        let mut search = Search::new(&g);
        for source in 0..g.n_edges() as u32 {
            for target in 0..g.n_edges() as u32 {
                for (a, b) in [(0.2, 0.8), (0.8, 0.2), (0.0, 1.0)] {
                    let (src, dst) = (at(&g, source, a), at(&g, target, b));
                    let expected = reference(&g, &m, &bans, &src, &dst);
                    for found in [
                        search.route(&g, &m, &src, &dst),
                        search.route_tight(&g, &m, &src, &dst, 4),
                        sidewinder_core::search::bidirectional::Bidirectional::new(&g).route(&g, &m, &src, &dst, 4),
                    ] {
                        assert_eq!(found.is_some(), expected.is_finite());
                        if let Some(found) = found {
                            close(found.weight as f64, expected, "literal history");
                            assert!(!bans.iter().any(|b| found.des.windows(b.len()).any(|p| p == b)));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn clipped_turn_bounds_include_via_history_and_allow_walks_to_ignore_it() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::landmark_tiles::{Catalog, Table};
    use std::sync::Arc;
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [4000, 0], [2000, 2000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4), (3, 5), (5, 1), (4, 5)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    let bans = vec![vec![0, 2, 4, 6], vec![2, 4, 8], vec![9, 5, 3]];
    install(&mut g, &bans);
    for (ceiling, boxed) in [(20.0, false), (200.0, false), (20.0, true), (200.0, true)] {
        let members: Vec<u32> = if boxed { vec![0, 1, 3, 4] } else { (0..g.n_nodes() as u32).collect() };
        let build = |metric: &Metric| {
            let table = Table::with_landmarks(&g, metric, ceiling, vec![0, 3, 5], &members);
            Some((Arc::new(Catalog::single(metric.p.clone(), table)), 1.0))
        };
        let mut m = Metric::cached(&g, Params::builtin("safer", None).unwrap());
        m.tiles = build(&m);
        for source in 0..g.n_edges() as u32 {
            for target in 0..g.n_edges() as u32 {
                let (src, dst) = (at(&g, source, 0.2), at(&g, target, 0.8));
                let expected = reference(&g, &m, &bans, &src, &dst);
                let f = Search::new(&g).route(&g, &m, &src, &dst);
                assert_eq!(f.is_some(), expected.is_finite());
                if let Some(f) = f {
                    close(f64::from(f.weight), expected, "turn potential with via history");
                }
            }
        }
        let mut walking = Metric::cached(&g, Params::builtin("walk-chill", None).unwrap());
        walking.tiles = build(&walking);
        let (src, dst) = (at(&g, 0, 0.2), at(&g, 3, 0.8));
        crate::compare(&g, &walking, &src, &dst, &mut Search::new(&g));
    }
}

/// A reach search with banned sequences pauses with final answers, every
/// clone of a street's directions counted, and resumes to the whole search.
#[test]
fn reach_pauses_are_final_through_banned_sequences() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::search::Tree;
    let mut n = Network::new(&[[0, 0], [1000, 0], [2000, 0], [3000, 0], [4000, 0], [2000, 2000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4), (3, 5), (5, 1), (4, 5)] {
        n.edge(a, b);
    }
    let mut g = n.build();
    install(&mut g, &[vec![0, 2, 4, 6], vec![2, 4, 8], vec![9, 5, 3], vec![6, 12, 10, 2]]);
    let (mut complete, mut paused, mut whole) = (Tree::new(&g), Tree::new(&g), Tree::new(&g));
    for m in [Metric::cached(&g, plain()), Metric::cached(&g, Params::builtin("safer", None).unwrap())] {
        for source in 0..g.n_edges() as u32 {
            let src = at(&g, source, 0.3);
            complete.forward(&g, &m, &src, src.point, f32::INFINITY);
            for target in 0..g.n_edges() as u32 {
                for seconds in [1.0, 30.0, 1e5] {
                    let near = [at(&g, target, 0.7)];
                    let far = [at(&g, (target + 2) % g.n_edges() as u32, 0.4)];
                    let early = paused.forward_time_reach(&g, &m, &src, seconds, &near, &far);
                    let (a, b) = (paused.to_point(&g, &m, &near[0]), complete.to_point(&g, &m, &near[0]));
                    if early {
                        assert_eq!(a, b, "{source} -> {target} in {seconds} s");
                    } else {
                        assert_eq!(a.filter(|r| r.2 <= seconds), b.filter(|r| r.2 <= seconds));
                    }
                    whole.forward_time_reach(&g, &m, &src, seconds, &[], &[near[0], far[0]]);
                    whole.resume(&g, &m);
                    paused.resume(&g, &m);
                    assert_eq!(paused.settled, whole.settled);
                    for e in 0..g.n_edges() as u32 {
                        let p = at(&g, e, 0.5);
                        assert_eq!(paused.to_point(&g, &m, &p), whole.to_point(&g, &m, &p));
                    }
                }
            }
        }
    }
}
