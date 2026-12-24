//! Contraction hierarchy tests: the union of every mode's moves, its nested
//! dissection order, and its chordal completion,
//! each against a slow independent oracle on small networks.
use sidewinder_core::test_support as support;

use sidewinder_core::graph::{Graph, NONE};
use sidewinder_core::hierarchy::{self, Junctions, Lift, OrderParams, Union};
use sidewinder_core::kinds::{N_CAR_BAN, N_VIA_BAN};
use std::collections::{BTreeSet, HashSet, VecDeque};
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

fn leak<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

/// Via bans for one traveller: sequences of two or three directions, each
/// leaving where the last arrived (a turn ban, or a via way's).
fn random_bans(g: &Graph, rng: &mut Random, count: u32) -> Vec<Vec<u32>> {
    let mut bans = Vec::new();
    for _ in 0..count {
        let mut path = vec![rng.next(g.n_edges() as u32 * 2)];
        for _ in 0..1 + rng.next(2) {
            let arcs = g.out_arcs(g.head(*path.last().unwrap()));
            path.push(arcs[rng.next(arcs.len() as u32) as usize]);
        }
        bans.push(path);
    }
    bans
}

fn install(g: &mut Graph, bans: &[Vec<u32>], car: bool) {
    let ex = sidewinder_core::via_bans::expand(bans, g.n_edges() * 2, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
    let mut flags = g.node_flags.to_vec();
    for v in ex.junctions {
        flags[v as usize] |= u32::from(if car { N_CAR_BAN } else { N_VIA_BAN });
    }
    g.node_flags = leak(flags);
    if car {
        g.car_via_states = leak(ex.states);
        g.car_via_turns = leak(ex.turns);
        g.car_via_back = leak(ex.back);
        g.car_via_clones = leak(ex.clones);
    } else {
        g.via_states = leak(ex.states);
        g.via_turns = leak(ex.turns);
        g.via_back = leak(ex.back);
        g.via_clones = leak(ex.clones);
    }
}

/// A jittered grid with streets missing and some diagonals, chains of
/// degree-2 junctions, dead ends, parallel streets, a loop, a ring of
/// through junctions on its own and a lone junction; then the bike's and
/// the car's via bans.
fn network(seed: u32, side: i32) -> Graph {
    let mut rng = Random(seed);
    let at = |x: i32, y: i32, rng: &mut Random| [-900_000_000 + x * 4000 + rng.next(900) as i32, 380_000_000 + y * 3000 + rng.next(900) as i32];
    let mut nodes: Vec<[i32; 2]> = Vec::new();
    for y in 0..side {
        for x in 0..side {
            nodes.push(at(x, y, &mut rng));
        }
    }
    let mut streets: Vec<(u32, u32)> = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let v = (y * side + x) as u32;
            if x + 1 < side && rng.next(10) < 8 {
                streets.push((v, v + 1));
            }
            if y + 1 < side && rng.next(10) < 8 {
                streets.push((v, v + side as u32));
            }
            if x + 1 < side && y + 1 < side && rng.next(10) == 0 {
                streets.push((v, v + side as u32 + 1));
            }
        }
    }
    // Chains: a street split by one or two junctions between its ends.
    let mut split = Vec::new();
    for &(a, b) in &streets {
        if rng.next(4) == 0 {
            let (pa, pb) = (nodes[a as usize], nodes[b as usize]);
            let mut prev = a;
            for k in 1..=1 + rng.next(2) as i32 {
                let m = nodes.len() as u32;
                nodes.push([pa[0] + (pb[0] - pa[0]) * k / 3, pa[1] + (pb[1] - pa[1]) * k / 3]);
                split.push((prev, m));
                prev = m;
            }
            split.push((prev, b));
        } else {
            split.push((a, b));
        }
    }
    let mut streets = split;
    // Dead ends, and a parallel street now and then.
    for _ in 0..side {
        let v = rng.next((side * side) as u32);
        let p = nodes[v as usize];
        let end = nodes.len() as u32;
        nodes.push([p[0] + 700, p[1] + 1100]);
        streets.push((v, end));
        if rng.next(2) == 0 {
            let w = nodes.len() as u32;
            nodes.push([p[0] + 1400, p[1] + 1900]);
            streets.push((end, w));
        }
    }
    for _ in 0..2 {
        let i = rng.next(streets.len() as u32) as usize;
        streets.push(streets[i]);
    }
    // A ring of three through junctions, and a lone junction.
    let r = nodes.len() as u32;
    nodes.extend([
        [-890_000_000, 370_000_000],
        [-889_990_000, 370_000_000],
        [-889_995_000, 370_008_000],
        [-880_000_000, 370_000_000],
    ]);
    streets.extend([(r, r + 1), (r + 1, r + 2), (r + 2, r)]);
    let mut n = Network::new(&nodes);
    for &(a, b) in &streets {
        n.edge(a, b);
    }
    // A loop at the first junction.
    let p = nodes[0];
    n.edge(0, 0).shape = vec![p, [p[0] + 500, p[1] - 700], [p[0] - 500, p[1] - 700], p];
    let mut g = n.build();
    let bike = random_bans(&g, &mut rng, side as u32);
    install(&mut g, &bike, false);
    let car = random_bans(&g, &mut rng, side as u32);
    install(&mut g, &car, true);
    g
}

fn graphs() -> Vec<Graph> {
    (1..=6).map(|seed| network(seed * 7919, 6 + seed as i32 % 3 * 2)).collect()
}

fn params(lift: Lift, leaf: usize) -> OrderParams {
    OrderParams {
        lift,
        leaf,
        ..OrderParams::default()
    }
}

/// Every move any mode makes is a transition, and nothing else is: walking
/// takes every arc at a junction; the bike's and the car's tables may send
/// a move to one of their clones, or ban it.
#[test]
fn the_union_is_every_modes_moves() {
    for g in graphs() {
        let u = Union::from_graph(&g).unwrap();
        let (dirs, nb) = (g.n_edges() * 2, g.via_states.len());
        assert!(nb > 0 && !g.car_via_states.is_empty(), "the fixture has clones of both kinds");
        assert_eq!(u.n_states(), dirs + nb + g.car_via_states.len());
        let mut expected: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); u.n_states()];
        for x in 0..dirs as u32 {
            expected[x as usize].extend(g.out_arcs(g.head(x)));
        }
        for (car, offset) in [(false, 0), (true, nb as u32)] {
            let t = g.via_tables(car);
            let union_id = |y: u32| if y as usize >= dirs { y + offset } else { y };
            for x in 0..t.len() as u32 {
                for &a in g.out_arcs(g.head(t.physical::<true>(x))) {
                    let y = t.next_state::<true>(x, a);
                    if y != NONE {
                        expected[union_id(x) as usize].insert(union_id(y));
                    }
                }
            }
        }
        for x in 0..u.n_states() as u32 {
            let got: BTreeSet<u32> = u.successors(x).iter().copied().collect();
            assert_eq!(got, expected[x as usize], "state {x}");
            let physical = match x as usize {
                i if i < dirs => x,
                i if i < dirs + nb => g.via_states[i - dirs],
                i => g.car_via_states[i - dirs - nb],
            };
            assert_eq!(u.physical(x), physical);
        }
    }
}

/// The elimination game played slowly: contract each state in rank order,
/// joining its higher neighbours. The hierarchy has exactly its arcs, so
/// every arc is a transition or a fill arc; each parent is the lowest
/// higher neighbour; and a state's higher neighbours, its parent aside, are
/// its parent's (the elimination tree).
#[test]
fn the_hierarchy_is_the_elimination_game() {
    for g in graphs() {
        let u = Union::from_graph(&g).unwrap();
        for p in [params(Lift::Stretch, 4), params(Lift::Junction, 4), params(Lift::Stretch, 64)] {
            let order = hierarchy::order(&u, &p);
            let h = hierarchy::contract(&u, &order).unwrap();
            let n = u.n_states();
            let mut adj: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); n];
            let mut transitions = HashSet::new();
            for x in 0..n as u32 {
                for &y in u.successors(x) {
                    let (a, b) = (h.rank[x as usize], h.rank[y as usize]);
                    if a != b {
                        adj[a as usize].insert(b);
                        adj[b as usize].insert(a);
                        transitions.insert((a.min(b), a.max(b)));
                    }
                }
            }
            let mut fill_from: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); n];
            for z in 0..n as u32 {
                let up: Vec<u32> = adj[z as usize].iter().copied().filter(|&y| y > z).collect();
                assert_eq!(h.up(z), &up[..], "{:?}: upward arcs of {z}", p.lift);
                assert_eq!(h.parent[z as usize], up.first().copied().unwrap_or(NONE));
                for (i, &x) in up.iter().enumerate() {
                    for &y in &up[i + 1..] {
                        adj[x as usize].insert(y);
                        adj[y as usize].insert(x);
                        fill_from[x as usize].insert(y);
                    }
                }
            }
            for x in 0..n as u32 {
                for &y in h.up(x) {
                    assert!(transitions.contains(&(x, y)) || fill_from[x as usize].contains(&y), "arc {x}-{y} is neither");
                }
                let parent = h.parent[x as usize];
                if parent != NONE {
                    let theirs: HashSet<u32> = h.up(parent).iter().copied().collect();
                    assert!(h.up(x)[1..].iter().all(|y| theirs.contains(y)), "{x}'s neighbours aren't its parent's");
                }
            }
            assert_eq!(h.original_arcs, transitions.len());
        }
    }
}

/// The order is a permutation of the states, the same on any number of
/// threads, for either lift; and the junction order, of the junctions.
#[test]
fn the_order_is_the_same_on_any_number_of_threads() {
    let on = |threads: usize, f: &(dyn Fn() -> Vec<u32> + Sync)| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(f)
    };
    for g in graphs() {
        let u = Union::from_graph(&g).unwrap();
        for p in [params(Lift::Stretch, 4), params(Lift::Junction, 4), params(Lift::Stretch, 16)] {
            let orders: Vec<Vec<u32>> = [1, 2, 3, 8].iter().map(|&threads| on(threads, &|| hierarchy::order(&u, &p))).collect();
            let mut sorted = orders[0].clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..u.n_states() as u32).collect::<Vec<_>>());
            assert!(orders.iter().all(|o| *o == orders[0]), "{:?}", p.lift);
        }
        let j = Junctions::of(&g);
        for leaf in [4, 16, 64] {
            let p = params(Lift::Junction, leaf);
            let orders: Vec<Vec<u32>> = [1, 2, 3, 8].iter().map(|&threads| on(threads, &|| hierarchy::junction_order(&j, &p))).collect();
            let mut sorted = orders[0].clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..g.n_nodes() as u32).collect::<Vec<_>>());
            assert!(orders.iter().all(|o| *o == orders[0]), "junctions, leaf {leaf}");
        }
    }
}

/// Each state's clones come right after it, whatever the lift; with
/// stretches lifted, a stretch's states are together; with junctions, the
/// states arriving at a junction are.
#[test]
fn lifting_keeps_a_places_states_together() {
    for g in graphs() {
        let u = Union::from_graph(&g).unwrap();
        for lift in [Lift::Stretch, Lift::Junction] {
            let order = hierarchy::order(&u, &params(lift, 4));
            let mut rank = vec![0usize; order.len()];
            for (r, &x) in order.iter().enumerate() {
                rank[x as usize] = r;
            }
            for x in u.dirs()..u.n_states() {
                let d = u.physical(x as u32) as usize;
                assert!(rank[x] > rank[d], "a clone before its direction");
            }
            if lift == Lift::Junction {
                for v in 0..u.n_junctions() as u32 {
                    let mut states = Vec::new();
                    u.arrivals(v, &mut states);
                    let ranks: Vec<usize> = states.iter().map(|&x| rank[x as usize]).collect();
                    if let (Some(lo), Some(hi)) = (ranks.iter().min(), ranks.iter().max()) {
                        assert_eq!(hi - lo + 1, ranks.len(), "junction {v}'s states are split");
                    }
                }
            }
        }
    }
}

/// The directions each arc can carry are exactly the paths through lower
/// states, found by a breadth-first search.
#[test]
fn directions_are_the_paths_through_lower_states() {
    for g in graphs().into_iter().take(3) {
        let u = Union::from_graph(&g).unwrap();
        let order = hierarchy::order(&u, &params(Lift::Stretch, 4));
        let h = hierarchy::contract(&u, &order).unwrap();
        let (up, down, _) = h.directions(&u);
        // Whether a path leads from hierarchy id a to b through ids below both.
        let reaches = |a: u32, b: u32| {
            let floor = a.min(b);
            let mut seen = HashSet::from([a]);
            let mut queue = VecDeque::from([order[a as usize]]);
            while let Some(x) = queue.pop_front() {
                for &y in u.successors(x) {
                    let r = h.rank[y as usize];
                    if r == b {
                        return true;
                    }
                    if r < floor && seen.insert(r) {
                        queue.push_back(y);
                    }
                }
            }
            false
        };
        for x in 0..h.n_states() as u32 {
            for (i, &y) in h.up(x).iter().enumerate() {
                let a = h.up_first[x as usize] as usize + i;
                assert_eq!(up[a], reaches(x, y), "{x} up to {y}");
                assert_eq!(down[a], reaches(y, x), "{y} down to {x}");
            }
        }
    }
}

/// The file holds what was built, and the downward arcs are the upward
/// ones by their upper end; another map's file is refused.
#[test]
fn the_file_reads_back() {
    let g = network(4242, 8);
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let path = std::env::temp_dir().join(format!("sidewinder-hier-{}.hier", std::process::id()));
    let meta = serde_json::json!({"graph": hierarchy::stamp_of(&g)});
    let size = h.write(&path, &meta).unwrap();
    assert_eq!(size, std::fs::metadata(&path).unwrap().len());
    let l = hierarchy::load(&path, &g).unwrap();
    let other = hierarchy::load(&path, &network(4242, 10)).err().map(|e| e.to_string());
    std::fs::remove_file(&path).unwrap();
    assert!(other.is_some_and(|e| e.contains("another map")), "another map's hierarchy is refused");
    let r = &l.hierarchy;
    assert_eq!(r.rank, h.rank);
    assert_eq!(r.up_first, h.up_first);
    assert_eq!(r.up_head, h.up_head);
    assert_eq!(r.parent, h.parent);
    assert_eq!(l.meta["junctions"], h.n_states());
    assert_eq!(l.meta["format"], hierarchy::FORMAT);
    assert_eq!(l.id(), h.id());
    assert_eq!(r.id(), h.id());
    assert!(l.has_down());
    let d = l.down.as_ref().expect("full hierarchy carries downward lists");
    for y in 0..h.n_states() {
        for i in d.first[y] as usize..d.first[y + 1] as usize {
            let (x, a) = (d.head[i], d.arc[i] as usize);
            assert_eq!(h.up_head[a] as usize, y);
            assert!(h.up_first[x as usize] as usize <= a && a < h.up_first[x as usize + 1] as usize);
        }
        assert!(d.head[d.first[y] as usize..d.first[y + 1] as usize].is_sorted());
    }
    assert_eq!(d.first[h.n_states()] as usize, h.n_arcs());
}

/// Collapsing chains keeps every junction that isn't a plain through
/// junction and drops two states for each through junction.
#[test]
fn collapsing_drops_two_states_per_through_junction() {
    let mut all_rings = 0;
    for g in graphs() {
        let u = Union::from_graph(&g).unwrap();
        let c = u.collapsed().unwrap();
        let mut cloned = HashSet::new();
        for &d in &u.clone_of {
            cloned.insert(d / 2);
        }
        let is_through: Vec<bool> = (0..u.n_junctions() as u32)
            .map(|v| {
                let a = u.out_arcs(v);
                a.len() == 2
                    && a[0] / 2 != a[1] / 2
                    && a.iter()
                        .all(|&d| u.edge_from[d as usize / 2] != u.edge_to[d as usize / 2] && !cloned.contains(&(d / 2)))
                    && g.node_flags[v as usize] & u32::from(N_VIA_BAN | N_CAR_BAN) == 0
            })
            .collect();
        let through = is_through.iter().filter(|&&t| t).count();
        // A ring of through junctions alone keeps one: a piece of through
        // junctions with as many stretches as junctions.
        let mut piece: Vec<usize> = (0..u.n_junctions()).collect();
        fn root(piece: &mut [usize], v: usize) -> usize {
            if piece[v] != v {
                piece[v] = root(piece, piece[v]);
            }
            piece[v]
        }
        let inner: Vec<bool> = (0..u.n_stretches())
            .map(|s| is_through[u.edge_from[s] as usize] && is_through[u.edge_to[s] as usize])
            .collect();
        for s in (0..u.n_stretches()).filter(|&s| inner[s]) {
            let (ra, rb) = (root(&mut piece, u.edge_from[s] as usize), root(&mut piece, u.edge_to[s] as usize));
            piece[ra] = rb;
        }
        let mut size = vec![0usize; u.n_junctions()];
        let mut stretches = vec![0usize; u.n_junctions()];
        for v in (0..u.n_junctions()).filter(|&v| is_through[v]) {
            size[root(&mut piece, v)] += 1;
        }
        for s in (0..u.n_stretches()).filter(|&s| inner[s]) {
            stretches[root(&mut piece, u.edge_from[s] as usize)] += 1;
        }
        let rings = (0..u.n_junctions()).filter(|&v| size[v] > 0 && size[v] == stretches[v]).count();
        all_rings += rings;
        assert_eq!(c.n_junctions(), u.n_junctions() - through + rings);
        assert_eq!(c.n_states(), u.n_states() - 2 * (through - rings));
        assert_eq!(c.clone_of.len(), u.clone_of.len());
        let order = hierarchy::order(&c, &OrderParams::default());
        hierarchy::contract(&c, &order).unwrap();
    }
    // The fixture's ring, where no via ban landed on it.
    assert!(all_rings > 0);
}

/// The cheapest way from every junction on to the finish's junctions over
/// stretches, each direction weighed by `w`: Dijkstra backwards, in f64.
fn way_on(g: &Graph, w: &[f32], seeds: &[(u32, f32)]) -> Vec<f64> {
    use std::cmp::Reverse;
    let mut dist = vec![f64::INFINITY; g.n_nodes()];
    let mut heap = std::collections::BinaryHeap::new();
    for &(v, c) in seeds {
        if f64::from(c) < dist[v as usize] {
            dist[v as usize] = f64::from(c);
            heap.push(Reverse((f64::from(c).to_bits(), v)));
        }
    }
    while let Some(Reverse((bits, x))) = heap.pop() {
        let d = f64::from_bits(bits);
        if d > dist[x as usize] {
            continue;
        }
        for &a in g.out_arcs(x) {
            // a leaves x; its reverse arrives at x from a's far end.
            let (y, cost) = (g.head(a), f64::from(w[(a ^ 1) as usize]));
            if d + cost < dist[y as usize] {
                dist[y as usize] = d + cost;
                heap.push(Reverse(((d + cost).to_bits(), y)));
            }
        }
    }
    dist
}

/// The junction hierarchy of a network, on milestone 2's order.
fn junction_hierarchy(g: &Graph) -> hierarchy::Hierarchy {
    let j = Junctions::of(g);
    hierarchy::junction_hierarchy(&j, &hierarchy::junction_order(&j, &params(Lift::Junction, 4))).unwrap()
}

/// Node-based potentials: customizing the
/// junction hierarchy and searching it from a finish give every junction
/// the cheapest way on over stretches, never more and only rounding less,
/// with and without each direction's least turn added, as f32 and as u16.
#[test]
fn junction_potentials_are_the_cheapest_way_on() {
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::search::potential::Query;
    use std::sync::Arc;
    for (i, g) in graphs().into_iter().enumerate() {
        let topology = Arc::new(junction_hierarchy(&g));
        let j = Junctions::of(&g);
        let mut rng = Random(i as u32 * 31 + 7);
        let mut query = Query::default();
        for model in ["safer", "direct", "explore", "walk-direct"] {
            let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
            for least_turn in [false, true] {
                if least_turn && m.sided() {
                    continue;
                }
                let w = customize::direction_weights(&m, least_turn);
                for encoding in [Encoding::F32, Encoding::U16] {
                    let pots = Potentials::customize(topology.clone(), &j, &w, encoding);
                    // u16 loses under 2^-11 of each arc, or 2^-10 below 2.
                    let (rel, abs) = match encoding {
                        Encoding::F32 => (1e-6, 1e-3),
                        Encoding::U16 => (1.0 / 2048.0, 0.05),
                    };
                    for _ in 0..12 {
                        let n = g.n_nodes() as u32;
                        let seeds = [(rng.next(n), rng.next(500) as f32 * 0.37), (rng.next(n), rng.next(500) as f32 * 0.37)];
                        query.prepare(&pots, &seeds);
                        let expected = way_on(&g, &w, &seeds);
                        // Asked in a scattered order, so the memo fills every way.
                        for k in 0..n {
                            let v = (k * 7919 + rng.next(n)) % n;
                            let got = f64::from(query.get(&pots, v));
                            let want = expected[v as usize];
                            let context = format!("{model}, least turn {least_turn}, {encoding:?}, junction {v}");
                            if want.is_infinite() {
                                assert!(got.is_infinite(), "{context}: {got} where there's no way");
                            } else {
                                assert!(got <= want, "{context}: {got} over {want}");
                                assert!(got >= want * (1.0 - rel) - abs, "{context}: {got} well under {want}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The search with a node-based potential, with or without the least turns,
/// finds what it finds without one, on networks with the bike's and the
/// car's via bans, by every profile, walks sided and not.
#[test]
fn junction_potentials_keep_the_best_route() {
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::search::Search;
    use std::sync::Arc;
    for (i, g) in graphs().into_iter().enumerate() {
        let topology = Arc::new(junction_hierarchy(&g));
        let j = Junctions::of(&g);
        let mut rng = Random(i as u32 * 17 + 3);
        let queries: Vec<_> = (0..40)
            .map(|_| {
                let e = g.n_edges() as u32;
                (
                    support::at(&g, rng.next(e), rng.next(11) as f64 / 10.0),
                    support::at(&g, rng.next(e), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let (mut plain, mut with) = (Search::new(&g), Search::new(&g));
        for model in ["safer", "direct", "explore", "walk-direct", "walk-chill"] {
            for sides in [false, true] {
                let mut p = Params::builtin(model, None).unwrap();
                if !p.foot && sides {
                    continue;
                }
                p.sides = sides;
                let m = Metric::cached(&g, p);
                for least_turn in [false, true] {
                    if least_turn && m.sided() {
                        continue;
                    }
                    let w = customize::direction_weights(&Metric::lazy(&g, m.p.clone()), least_turn);
                    let mut pm = m.clone();
                    pm.potential = Some(hierarchy::Estimate::exact(Arc::new(Potentials::customize(
                        topology.clone(),
                        &j,
                        &w,
                        Encoding::U16,
                    ))));
                    for (src, dst) in &queries {
                        let expected = plain.route(&g, &m, src, dst);
                        let found = with.route(&g, &pm, src, dst);
                        let context = format!(
                            "network {i}, {model} sides {sides} least turn {least_turn}, {}:{} -> {}:{}",
                            src.edge, src.frac, dst.edge, dst.frac
                        );
                        assert_eq!(found.is_some(), expected.is_some(), "{context}");
                        if let (Some(found), Some(expected)) = (found, expected) {
                            support::close(f64::from(found.weight), f64::from(expected.weight), &context);
                        }
                    }
                }
            }
        }
    }
}

/// The cheapest way from junction `from` to every junction over stretches
/// weighed by `w` (`forward`), or from every junction to `from`, through
/// junctions ranked below `floor` only, the ends aside: Dijkstra in f64.
fn through_lower(g: &Graph, h: &hierarchy::Hierarchy, w: &[f32], from: u32, floor: u32, forward: bool) -> Vec<f64> {
    use std::cmp::Reverse;
    let mut dist = vec![f64::INFINITY; g.n_nodes()];
    let mut heap = std::collections::BinaryHeap::new();
    dist[from as usize] = 0.0;
    heap.push(Reverse((0f64.to_bits(), from)));
    while let Some(Reverse((bits, v))) = heap.pop() {
        let d = f64::from_bits(bits);
        if d > dist[v as usize] || (v != from && h.rank[v as usize] >= floor) {
            continue;
        }
        for &a in g.out_arcs(v) {
            let u = g.head(a);
            // Forward along `a`, or backward along its reverse, into `v`.
            let cost = f64::from(w[if forward { a } else { a ^ 1 } as usize]);
            if u != v && d + cost < dist[u as usize] {
                dist[u as usize] = d + cost;
                heap.push(Reverse(((d + cost).to_bits(), u)));
            }
        }
    }
    dist
}

/// Customization's
/// up and down weights are an f64 Dijkstra's between each arc's ends
/// through the junctions below both (exact, but for the order of the sums);
/// rounded down to u16 they are at most that and within a step of it, and
/// to f32 within an f32's. Every profile of the pool, least turns by bike.
#[test]
fn customization_is_the_cheapest_way_through_lower_junctions() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{customize, weights};
    for g in graphs() {
        let h = junction_hierarchy(&g);
        let down = h.down();
        let j = Junctions::of(&g);
        let mut junction = vec![0u32; h.n_states()];
        for (v, &r) in h.rank.iter().enumerate() {
            junction[r as usize] = v as u32;
        }
        for model in ["safer", "direct", "explore", "walk-direct", "car"] {
            let profile = weights::Profile::of(&g, model, &Params::builtin(model, None).unwrap());
            assert_eq!(profile.least_turn, !model.starts_with("walk"), "{model}");
            assert_eq!(profile.turn_split, profile.least_turn, "{model}");
            assert_eq!(profile.car_knobs.is_some(), model == "car", "{model}");
            let w = customize::direction_weights(&profile.metric(&g), profile.least_turn);
            let exact = customize::exact(&h, &down, &j, &w);
            let (up16, down16, counts) = weights::encode_all(&exact);
            assert_eq!(counts.saturated, 0);
            let mut finite = 0;
            for x in 0..h.n_states() as u32 {
                let v = junction[x as usize];
                let (to, from) = (through_lower(&g, &h, &w, v, x, true), through_lower(&g, &h, &w, v, x, false));
                for (i, &y) in h.up(x).iter().enumerate() {
                    let a = h.up_first[x as usize] as usize + i;
                    let u = junction[y as usize] as usize;
                    for (got, want, code, way) in [(exact[a][0], to[u], up16[a], "up"), (exact[a][1], from[u], down16[a], "down")] {
                        let context = format!("{model}: arc {x}-{y} {way}");
                        if want.is_infinite() {
                            assert!(got.is_infinite() && code == weights::NO_WAY, "{context}: {got} where there's no way");
                            continue;
                        }
                        finite += 1;
                        assert!((got - want).abs() <= want * 1e-12, "{context}: {got}, Dijkstra {want}");
                        let stored = f64::from(weights::decode(code));
                        assert!(stored <= got && got - stored < weights::step(code), "{context}: u16 {stored} for {got}");
                        let f = f64::from(customize::f32_down(got));
                        assert!(f <= got && got - f <= got * f64::from(f32::EPSILON), "{context}: f32 {f} for {got}");
                    }
                }
            }
            assert!(model == "car" || finite > h.n_arcs(), "{model}: most arcs carry a way");
        }
    }
}

/// Customization gives the same weights, to the bit, on any number of
/// threads, with junctions pulled one task each or each in parallel.
#[test]
fn customization_is_the_same_on_any_number_of_threads() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{customize, weights};
    let g = network(31337, 24);
    let h = junction_hierarchy(&g);
    let down = h.down();
    let j = Junctions::of(&g);
    let profile = weights::Profile::of(&g, "safer", &Params::builtin("safer", None).unwrap());
    let w = customize::direction_weights(&profile.metric(&g), profile.least_turn);
    let bits = |e: Vec<[f64; 2]>| e.into_iter().flat_map(|a| [a[0].to_bits(), a[1].to_bits()]).collect::<Vec<u64>>();
    let one = bits(customize::exact(&h, &down, &j, &w));
    for threads in [1, 2, 3, 8] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        for heavy in [usize::MAX, 0, 1 << 12] {
            let got = bits(pool.install(|| customize::exact_with(&h, &down, &j, &w, heavy)));
            assert!(got == one, "{threads} threads, heavy from {heavy}");
        }
    }
}

/// Each direction's weight for the perfect customization's tests: a
/// profile's, or small whole numbers with many ties, ways of nothing and
/// one-way streets (sums exact in f64, f32 and u16 alike).
fn trial_weights(g: &Graph, model: &str, rng: &mut Random) -> Vec<f32> {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{customize, weights};
    if model != "whole" {
        let profile = weights::Profile::of(g, model, &Params::builtin(model, None).unwrap());
        return customize::direction_weights(&profile.metric(g), profile.least_turn);
    }
    (0..g.n_edges() * 2)
        .map(|_| match rng.next(12) {
            0 | 1 => 0.0,
            2 => f32::INFINITY,
            r => (r % 4 + 1) as f32,
        })
        .collect()
}

const TRIALS: [&str; 5] = ["whole", "safer", "walk-direct", "car", "whole"];

/// Perfect customization: every arc's weight each way is an f64
/// Dijkstra's between its ends through any junctions at all (exactly, for
/// whole numbers), on any number of triangles pulled in parallel; the
/// stored weights drop exactly the directions it made strictly cheaper and
/// keep the rest as basic customization had them, to the bit.
#[test]
fn perfect_customization_is_the_cheapest_way_through_any_junctions() {
    use sidewinder_core::hierarchy::customize;
    let (mut finite, mut dropped) = (0u64, 0u64);
    let mut graphs = graphs();
    graphs.extend((7..=10).map(|seed| network(seed * 7919, 9 + seed as i32 % 3)));
    for (i, g) in graphs.iter().enumerate() {
        let h = junction_hierarchy(g);
        let down = h.down();
        let j = Junctions::of(g);
        let mut junction = vec![0u32; h.n_states()];
        for (v, &r) in h.rank.iter().enumerate() {
            junction[r as usize] = v as u32;
        }
        let mut rng = Random(i as u32 * 131 + 17);
        for model in TRIALS {
            let w = trial_weights(g, model, &mut rng);
            let basic = customize::exact(&h, &down, &j, &w);
            let perfect = customize::perfect_with(&h, &down, &j, &w, customize::HEAVY_TRIANGLES);
            for heavy in [0, usize::MAX] {
                let other = customize::perfect_with(&h, &down, &j, &w, heavy);
                assert!(
                    other.iter().flatten().zip(perfect.iter().flatten()).all(|(a, b)| a.to_bits() == b.to_bits()),
                    "{model}: heavy from {heavy}"
                );
            }
            let (pruned, count) = customize::pruned_with(&h, &down, &j, &w, customize::HEAVY_TRIANGLES);
            let mut counted = 0;
            for x in 0..h.n_states() as u32 {
                let v = junction[x as usize];
                let (to, from) = (through_lower(g, &h, &w, v, u32::MAX, true), through_lower(g, &h, &w, v, u32::MAX, false));
                for (k, &y) in h.up(x).iter().enumerate() {
                    let a = h.up_first[x as usize] as usize + k;
                    let u = junction[y as usize] as usize;
                    for (dir, want, way) in [(0, to[u], "up"), (1, from[u], "down")] {
                        let (got, was, kept) = (perfect[a][dir], basic[a][dir], pruned[a][dir]);
                        let context = format!("graph {i}, {model}: arc {x}-{y} {way}");
                        if want.is_infinite() {
                            assert!(
                                got.is_infinite() && was.is_infinite() && kept.is_infinite(),
                                "{context}: {got} where there's no way"
                            );
                            continue;
                        }
                        if model == "whole" {
                            assert_eq!(got, want, "{context}: Dijkstra {want}");
                        } else {
                            assert!((got - want).abs() <= want * 1e-12, "{context}: {got}, Dijkstra {want}");
                        }
                        assert!(got <= was, "{context}: perfect {got} over basic {was}");
                        if got < was {
                            assert!(kept.is_infinite(), "{context}: {was} kept where {got} beats it");
                            counted += u64::from(was.is_finite());
                        } else {
                            assert_eq!(kept.to_bits(), was.to_bits(), "{context}: dropped, though nothing beats it");
                        }
                        if was.is_finite() {
                            finite += 1;
                        }
                    }
                }
            }
            assert_eq!(count, counted, "graph {i}, {model}");
            dropped += count;
        }
    }
    let share = dropped as f64 / finite as f64;
    eprintln!("{dropped} of {finite} finite directions dropped ({:.1}%)", share * 100.0);
    assert!(share > 0.1, "only {:.1}% dropped", share * 100.0);
}

/// Dropping the beaten directions changes no potential: every
/// junction's, from any finish, bounded by any cutoff or not, as f32 and
/// as u16, is the one basic customization's weights give, to the bit for
/// whole numbers; for a profile's, never less (fewer ways), never over the
/// cheapest way on (still a lower bound), and its cutoff the same.
#[test]
fn dropping_beaten_directions_keeps_every_potential() {
    use sidewinder_core::hierarchy::customize::{self, Encoding, Potentials};
    use sidewinder_core::search::potential::Query;
    use std::sync::Arc;
    let (mut asked, mut moved) = (0u64, 0u64);
    for (i, g) in graphs().into_iter().enumerate() {
        let topology = Arc::new(junction_hierarchy(&g));
        let down = topology.down();
        let j = Junctions::of(&g);
        let mut rng = Random(i as u32 * 71 + 3);
        let n = g.n_nodes() as u32;
        let (mut q0, mut q1) = (Query::default(), Query::default());
        for model in TRIALS {
            let w = trial_weights(&g, model, &mut rng);
            let basic = customize::exact(&topology, &down, &j, &w);
            let (pruned, _) = customize::pruned_with(&topology, &down, &j, &w, customize::HEAVY_TRIANGLES);
            for encoding in [Encoding::F32, Encoding::U16] {
                let before = Potentials::of_exact(topology.clone(), &basic, encoding);
                let after = Potentials::of_exact(topology.clone(), &pruned, encoding);
                for leg in 0..24 {
                    let cost = |r: &mut Random| if model == "whole" { r.next(9) as f32 } else { r.next(500) as f32 * 0.37 };
                    let seeds = [(rng.next(n), cost(&mut rng)), (rng.next(n), cost(&mut rng))];
                    let from = [rng.next(n), rng.next(n)];
                    let (scale, extra) = [(1.0, 0.0), (1.0, 3.0), (1.5, 0.0), (2.0, 60.0)][leg % 4];
                    if leg % 3 == 0 {
                        q0.prepare(&before, &seeds);
                        q1.prepare(&after, &seeds);
                    } else {
                        q0.prepare_bounded(&before, &from, &seeds, scale, extra);
                        q1.prepare_bounded(&after, &from, &seeds, scale, extra);
                    }
                    let context = format!("graph {i}, {model}, {encoding:?}, leg {leg}");
                    assert_eq!(q0.cutoff().to_bits(), q1.cutoff().to_bits(), "{context}: cutoff");
                    let expected = way_on(&g, &w, &seeds);
                    for k in 0..n {
                        let v = (k * 7919 + leg as u32) % n;
                        let (was, got) = (q0.get(&before, v), q1.get(&after, v));
                        let want = expected[v as usize];
                        asked += 1;
                        if model == "whole" {
                            assert_eq!(got.to_bits(), was.to_bits(), "{context}, junction {v}: {got}, basic {was}");
                        } else {
                            assert!(got >= was, "{context}, junction {v}: {got} under basic {was}");
                            assert!(f64::from(got) <= want * (1.0 + 1e-12), "{context}, junction {v}: {got} over {want}");
                            moved += u64::from(got != was);
                        }
                    }
                }
            }
        }
    }
    eprintln!("{moved} of {asked} potentials moved by rounding");
}

/// The stored weights are the same, to the bit, on any number of threads
/// and however triangles are pulled; a stop asked before any level, up the
/// tree or back down, gives nothing.
#[test]
fn pruning_is_the_same_on_any_number_of_threads_and_stops() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::{customize, weights};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let g = network(31337, 24);
    let h = junction_hierarchy(&g);
    let down = h.down();
    let j = Junctions::of(&g);
    let profile = weights::Profile::of(&g, "safer", &Params::builtin("safer", None).unwrap());
    let w = customize::direction_weights(&profile.metric(&g), profile.least_turn);
    let bits = |e: (Vec<[f64; 2]>, u64)| (e.0.into_iter().flat_map(|a| [a[0].to_bits(), a[1].to_bits()]).collect::<Vec<u64>>(), e.1);
    let one = bits(customize::pruned_with(&h, &down, &j, &w, customize::HEAVY_TRIANGLES));
    assert!(one.1 > 0);
    for threads in [1, 2, 3, 8] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        for heavy in [usize::MAX, 0, 1 << 12] {
            let got = bits(pool.install(|| customize::pruned_with(&h, &down, &j, &w, heavy)));
            assert!(got == one, "{threads} threads, heavy from {heavy}");
        }
    }
    // Single-threaded deterministic cooperative cancellation check across both passes.
    let single = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let total_polls = AtomicUsize::new(0);
    let count_stop = || {
        total_polls.fetch_add(1, Ordering::Relaxed);
        false
    };
    assert!(single.install(|| customize::pruned_until(&h, &down, &j, &w, 0, &count_stop)).is_some());
    let polls = total_polls.into_inner();
    assert!(polls >= 2, "expected cooperative stop checks across both passes, got {polls}");
    for at in [0, 1, polls / 2, polls - 1] {
        let asked = AtomicUsize::new(0);
        let stop = || asked.fetch_add(1, Ordering::Relaxed) >= at;
        assert!(
            single.install(|| customize::pruned_until(&h, &down, &j, &w, 0, &stop)).is_none(),
            "stopped at poll {at} of {polls}"
        );
    }
    let asked = AtomicUsize::new(0);
    let stop = || asked.fetch_add(1, Ordering::Relaxed) >= polls;
    assert!(single.install(|| customize::pruned_until(&h, &down, &j, &w, 0, &stop)).is_some());
    // Multi-threaded immediate and early cancellation.
    assert!(customize::pruned_until(&h, &down, &j, &w, 0, &|| true).is_none());
    let asked = AtomicUsize::new(0);
    assert!(customize::pruned_until(&h, &down, &j, &w, 0, &|| asked.fetch_add(1, Ordering::Relaxed) >= 1).is_none());
}

/// A weights file holds the codes it was written with, names its profile,
/// and is refused for another hierarchy or map.
#[test]
fn weights_files_read_back_and_refuse_another_hierarchy() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::weights;
    let g = network(4242, 8);
    let h = junction_hierarchy(&g);
    let down = h.down();
    let dir = std::env::temp_dir().join(format!("sidewinder-weights-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hier = dir.join("g.swmap.hier");
    h.write(&hier, &serde_json::json!({"graph": hierarchy::stamp_of(&g)})).unwrap();
    let id = h.id();
    for model in ["safer", "walk-direct", "car"] {
        let profile = weights::Profile::of(&g, model, &Params::builtin(model, None).unwrap());
        let c = weights::customize(&g, &h, &down, &profile);
        let path = weights::path_for(&hier, &profile);
        assert!(path.to_string_lossy().ends_with(&format!(".hier.{}", profile.key_hash())));
        let size = weights::write(&path, &g, &id, &profile, &c, &serde_json::json!({})).unwrap();
        assert!(size >= 4 * h.n_arcs() as u64);
        let l = weights::load(&path, &g, &id, h.n_arcs()).unwrap();
        assert_eq!(l.meta["profile"], model);
        assert_eq!(l.meta["key_hash"], profile.key_hash());
        for a in 0..h.n_arcs() {
            assert_eq!(l.up.get(a).to_bits(), weights::decode(c.up[a]).to_bits());
            assert_eq!(l.down.get(a).to_bits(), weights::decode(c.down[a]).to_bits());
        }
        let other = weights::load(&path, &g, "0000000000000000", h.n_arcs()).err().map(|e| e.to_string());
        assert!(other.is_some_and(|e| e.contains("another map or hierarchy")), "{model}");
        let other = weights::load(&path, &network(4242, 10), &id, h.n_arcs()).err();
        assert!(other.is_some(), "{model}: another map's weights are refused");
        // Pruned: the same codes but where a direction is dropped,
        // each counted as pruned and as no way.
        assert_eq!(c.counts.pruned, 0);
        let p = weights::customize_with(&g, &h, &down, &profile, true, &|| false).unwrap();
        let dropped = (0..h.n_arcs())
            .flat_map(|a| [(c.up[a], p.up[a]), (c.down[a], p.down[a])])
            .filter(|&(was, now)| {
                assert!(now == was || now == weights::NO_WAY, "{model}: {was} became {now}");
                now != was
            })
            .count() as u64;
        assert_eq!(p.counts.pruned, dropped, "{model}");
        assert_eq!(p.counts.none, c.counts.none + dropped, "{model}");
        assert!(model == "car" || dropped > 0, "{model}: nothing dropped");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Writes `g`'s hierarchy and each profile's weights into `dir`, as
/// `sidewinder hierarchy --customize` does; returns the `.hier`.
fn write_pool(g: &Graph, dir: &std::path::Path, names: &[&str]) -> std::path::PathBuf {
    write_pool_pruned(g, dir, names, false)
}

/// `write_pool`, with `--prune-dominated` or not.
fn write_pool_pruned(g: &Graph, dir: &std::path::Path, names: &[&str], prune: bool) -> std::path::PathBuf {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::weights;
    std::fs::create_dir_all(dir).unwrap();
    let h = junction_hierarchy(g);
    let hier = dir.join("g.swmap.hier");
    h.write(&hier, &serde_json::json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for name in names {
        let profile = weights::Profile::of(g, name, &Params::builtin(name, None).unwrap());
        let c = weights::customize_with(g, &h, &down, &profile, prune, &|| false).unwrap();
        weights::write(&weights::path_for(&hier, &profile), g, &id, &profile, &c, &serde_json::json!({})).unwrap();
    }
    hier
}

/// Potential estimates through via clones and walking sides:
/// on networks with the bike's and the car's via bans,
/// each request searched with the pool's estimate (its own profile's, or
/// another's divided by λ) finds what the search finds without one, walks
/// on their sides and with an absent side's price.
#[test]
fn the_pools_estimate_keeps_the_best_route_through_via_clones_and_sides() {
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::hierarchy::Pool;
    use sidewinder_core::search::Search;
    for (i, g) in graphs().into_iter().enumerate() {
        let dir = std::env::temp_dir().join(format!("sidewinder-pool-via-{}-{i}", std::process::id()));
        // Every other network's weights with the beaten directions dropped.
        let pool = Pool::load(
            &write_pool_pruned(&g, &dir, &["safer", "direct", "explore", "walk-direct", "walk-chill"], i % 2 == 1),
            &g,
        )
        .unwrap();
        assert!(pool.refused.is_empty(), "{:?}", pool.refused);
        let mut rng = Random(i as u32 * 29 + 5);
        let queries: Vec<_> = (0..32)
            .map(|_| {
                let e = g.n_edges() as u32;
                (
                    support::at(&g, rng.next(e), rng.next(11) as f64 / 10.0),
                    support::at(&g, rng.next(e), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let (mut plain, mut with) = (Search::new(&g), Search::new(&g));
        for mode in ["bike", "foot"] {
            for profile in ["calm", "direct", "explore"] {
                for (hills, settings) in [("any", false), ("avoid", true), ("seek", false)] {
                    let mut p = Params::for_request(mode, profile, settings, settings, hills, settings, settings).unwrap();
                    for (sides, absent) in [(false, 1.0), (true, 1.0), (true, 2.5)] {
                        if !p.foot && sides {
                            continue;
                        }
                        p.sides = sides;
                        p.absent_side_factor = absent;
                        // The potential turns weighted A* off; the plain
                        // search is exact.
                        p.long_leg_m = 0.0;
                        p.long_leg_weight = 1.0;
                        let m = Metric::cached(&g, p.clone());
                        let weighted = Params {
                            long_leg_weight: 1.5,
                            ..p.clone()
                        };
                        let pm = Metric::cached(&g, weighted.clone()).with_potential(pool.potential_for(&g, &weighted));
                        // Explore walks have no profile here: searched as before.
                        assert_eq!(pm.potential.is_some(), !(p.foot && profile == "explore"), "{mode} {profile}");
                        let pm = if pm.potential.is_some() { pm } else { m.clone() };
                        for (src, dst) in &queries {
                            let expected = plain.route(&g, &m, src, dst);
                            let found = with.route(&g, &pm, src, dst);
                            let context = format!(
                                "network {i}, {mode} {profile} hills {hills} settings {settings} sides {sides} absent {absent}, {}:{} -> {}:{}",
                                src.edge, src.frac, dst.edge, dst.frac
                            );
                            assert_eq!(found.is_some(), expected.is_some(), "{context}");
                            if let (Some(found), Some(expected)) = (found, expected) {
                                support::close(f64::from(found.weight), f64::from(expected.weight), &context);
                            }
                        }
                    }
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Cross-graph validation: a hierarchy made
/// for another map is refused with its reason; a weights file of another
/// hierarchy or map is left out with its reason while the rest serve; files
/// that aren't weights are passed over.
#[test]
fn a_pool_refuses_another_maps_files_and_keeps_the_rest() {
    use sidewinder_core::cost::Params;
    use sidewinder_core::hierarchy::Pool;
    let g = network(4242, 8);
    let dir = std::env::temp_dir().join(format!("sidewinder-pool-refusals-{}", std::process::id()));
    let hier = write_pool(&g, &dir, &["safer", "walk-direct"]);
    let pool = Pool::load(&hier, &g).unwrap();
    let mut names = pool.names();
    names.sort();
    assert_eq!(names, ["safer", "walk-direct"]);
    assert!(pool.refused.is_empty());
    // Another map's hierarchy: refused whole.
    let refused = Pool::load(&hier, &network(4242, 10)).err().map(|e| e.to_string());
    assert!(refused.is_some_and(|e| e.contains("another map")), "the hierarchy of another map");
    // Another hierarchy's weights beside this one: left out, the rest kept.
    let other_dir = dir.join("other");
    let other_hier = write_pool(&network(4243, 8), &other_dir, &["direct"]);
    let stray = std::fs::read_dir(&other_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p != &other_hier)
        .unwrap();
    let hash = stray.file_name().unwrap().to_string_lossy().rsplit('.').next().unwrap().to_string();
    std::fs::copy(&stray, dir.join(format!("g.swmap.hier.{hash}"))).unwrap();
    // Files that aren't weights: a partial write, and a name that's no key.
    std::fs::write(dir.join("g.swmap.hier.0123456789abcdef.partial"), b"x").unwrap();
    std::fs::write(dir.join("g.swmap.hier.notakey"), b"x").unwrap();
    let pool = Pool::load(&hier, &g).unwrap();
    assert_eq!(pool.profiles.len(), 2);
    assert_eq!(pool.refused.len(), 1, "{:?}", pool.refused);
    assert!(pool.refused[0].contains("another map or hierarchy"), "{:?}", pool.refused);
    // Nothing here bounds Alleycat or the car.
    assert!(pool.potential_for(&g, &Params::builtin("scofflaw", None).unwrap()).is_none());
    assert!(pool.potential_for(&g, &Params::builtin("car", None).unwrap()).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}
