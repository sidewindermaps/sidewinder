//! Build-only car connectivity. Rider topology and snapping remain untouched.
use crate::mapped_arrays::Big;
use sidewinder_core::{
    car::{CAR_ENDS_BWD, CAR_ENDS_FWD, CAR_ENDS_ONLY},
    graph::{Graph, NONE},
    kinds::{N_BLOCKS_CAR, N_CAR_BAN},
};

fn usable(g: &Graph, de: u32) -> bool {
    let c = g.car_ways[g.edge_way((de / 2) as usize) as usize];
    if de & 1 == 0 { c.fwd > 0 } else { c.bwd > 0 }
}
fn root(parent: &mut [u32], mut n: u32) -> u32 {
    while parent[n as usize] != n {
        parent[n as usize] = parent[parent[n as usize] as usize];
        n = parent[n as usize];
    }
    n
}
fn join(parent: &mut [u32], a: u32, b: u32) {
    let (a, b) = (root(parent, a), root(parent, b));
    parent[a.max(b) as usize] = a.min(b);
}

/// Undirected pieces are deliberate here: permissions at a trip's ends are
/// separate from directional reachability. Barriers do not join pieces.
pub fn ends(g: &Graph) -> (Vec<[u32; 2]>, usize, usize) {
    let n = g.n_edges();
    let open = |e: usize| usable(g, e as u32 * 2) || usable(g, e as u32 * 2 + 1);
    let restricted = |e: usize| {
        let c = g.car_ways[g.edge_way(e) as usize];
        c.flags & CAR_ENDS_ONLY != 0 || (c.fwd > 0 && c.flags & CAR_ENDS_FWD != 0) || (c.bwd > 0 && c.flags & CAR_ENDS_BWD != 0)
    };
    let mut parent: Big<u32> = Big::zeroed(n);
    for (i, p) in parent.iter_mut().enumerate() {
        *p = i as u32;
    }
    for v in 0..g.n_nodes() {
        if g.node_flags[v] & u32::from(N_BLOCKS_CAR) != 0 {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if open(e as usize) && !restricted(e as usize) {
                if let Some(a) = first {
                    join(&mut parent, a, e);
                } else {
                    first = Some(e);
                }
            }
        }
    }
    let mut sizes: Big<u32> = Big::zeroed(n);
    for e in 0..n {
        if open(e) && !restricted(e) {
            let r = root(&mut parent, e as u32);
            sizes[r as usize] += 1;
        }
    }
    // Each all-open component has its own largest public piece. A separate
    // island cannot be enclosed by private roads on another landmass.
    let mut land = Big::copy_of(&parent);
    for v in 0..g.n_nodes() {
        if g.node_flags[v] & u32::from(N_BLOCKS_CAR) != 0 {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if open(e as usize) {
                if let Some(a) = first {
                    join(&mut land, a, e);
                } else {
                    first = Some(e);
                }
            }
        }
    }
    let mut main = Big::filled(n, NONE);
    for e in 0..n {
        if sizes[e] == 0 {
            continue;
        }
        let r = root(&mut land, e as u32) as usize;
        let old = main[r];
        if old == NONE || sizes[e] > sizes[old as usize] {
            main[r] = e as u32;
        }
    }
    let mut enclosed: Big<u8> = Big::zeroed(n);
    for v in 0..g.n_nodes() {
        if g.node_flags[v] & u32::from(N_BLOCKS_CAR) != 0 {
            continue;
        }
        let arcs = g.out_arcs(v as u32);
        if !arcs.iter().any(|&de| open((de / 2) as usize) && restricted((de / 2) as usize)) {
            continue;
        }
        for &de in arcs {
            let e = (de / 2) as usize;
            if open(e) && !restricted(e) {
                let r = root(&mut parent, e as u32);
                if r != main[root(&mut land, e as u32) as usize] {
                    enclosed[r as usize] = 1;
                }
            }
        }
    }
    drop((land, main));
    let pieces = enclosed.iter().filter(|&&b| b != 0).count();
    // Mark every enclosed stretch before merging its public component into an area.
    let mut included: Big<u8> = Big::zeroed(n);
    for (e, include) in included.iter_mut().enumerate() {
        *include = u8::from(open(e) && (restricted(e) || enclosed[root(&mut parent, e as u32) as usize] != 0));
    }
    drop(enclosed);
    for v in 0..g.n_nodes() {
        if g.node_flags[v] & u32::from(N_BLOCKS_CAR) != 0 {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if included[e as usize] != 0 {
                if let Some(a) = first {
                    join(&mut parent, a, e);
                } else {
                    first = Some(e);
                }
            }
        }
    }
    sizes.fill(0);
    let mut areas = 0;
    let mut rows = Vec::new();
    for (e, &include) in included.iter().enumerate() {
        if include != 0 {
            let r = root(&mut parent, e as u32) as usize;
            if sizes[r] == 0 {
                areas += 1;
                sizes[r] = areas;
            }
            rows.push([e as u32, sizes[r]]);
        }
    }
    (rows, areas as usize, pieces)
}

fn physical(g: &Graph, state: u32) -> u32 {
    if (state as usize) < g.n_edges() * 2 {
        state
    } else {
        g.car_via_states[state as usize - g.n_edges() * 2]
    }
}
fn next(g: &Graph, state: u32, de: u32, v: usize) -> u32 {
    if !usable(g, de) {
        return NONE;
    }
    if g.node_flags[v] & u32::from(N_CAR_BAN) == 0 {
        return de;
    }
    if g.car_turn_bans.binary_search(&[physical(g, state), de]).is_ok() {
        return NONE;
    }
    g.car_via_turns
        .binary_search_by_key(&(state, de), |r| (r[0], r[1]))
        .map_or(de, |i| g.car_via_turns[i][2])
}

/// Iterative Tarjan on directed stretches and the via-ban automaton, including
/// ends-only roads. Count distinct physical stretches per SCC, not states or
/// directions. A stretch is an island iff no direction belongs to a component
/// of at least 200 stretches. U-turns are legal unless explicitly banned.
pub fn islands(g: &Graph) -> (Vec<u32>, usize, usize) {
    let n = g.n_edges() * 2 + g.car_via_states.len();
    let mut index = Big::filled(n, NONE);
    let mut low: Big<u32> = Big::zeroed(n);
    let mut active: Big<u8> = Big::zeroed(n);
    let mut stack = Vec::new();
    let mut dfs: Vec<(u32, u32)> = Vec::new();
    let mut tick = 0u32;
    let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
    let mut large: Big<u8> = Big::zeroed(g.n_edges());
    let mut seen = Big::filled(g.n_edges(), NONE);
    let mut component = 0u32;
    let mut small = 0;
    let mut members = Vec::new();
    for start in 0..n as u32 {
        if index[start as usize] != NONE || !usable(g, physical(g, start)) {
            continue;
        }
        index[start as usize] = tick;
        low[start as usize] = tick;
        tick += 1;
        active[start as usize] = 1;
        stack.push(start);
        dfs.push((start, 0));
        while let Some(&mut (state, ref mut at)) = dfs.last_mut() {
            let de = physical(g, state);
            let v = g.head(de) as usize;
            let arcs = g.out_arcs(v as u32);
            if (*at as usize) < arcs.len() {
                let out = arcs[*at as usize];
                let to = if g.node_flags[v] & u32::from(N_BLOCKS_CAR) != 0 && out != de ^ 1 {
                    NONE
                } else {
                    next(g, state, out, v)
                };
                *at += 1;
                if to == NONE {
                    continue;
                }
                if index[to as usize] == NONE {
                    index[to as usize] = tick;
                    low[to as usize] = tick;
                    tick += 1;
                    active[to as usize] = 1;
                    stack.push(to);
                    dfs.push((to, 0));
                } else if active[to as usize] != 0 {
                    low[state as usize] = low[state as usize].min(index[to as usize]);
                }
                continue;
            }
            dfs.pop();
            if let Some(&(parent, _)) = dfs.last() {
                low[parent as usize] = low[parent as usize].min(low[state as usize]);
            }
            if low[state as usize] == index[state as usize] {
                members.clear();
                loop {
                    let s = stack.pop().unwrap();
                    active[s as usize] = 0;
                    let e = (physical(g, s) / 2) as usize;
                    if seen[e] != component {
                        seen[e] = component;
                        members.push(e);
                    }
                    if s == state {
                        break;
                    }
                }
                if members.len() >= 200 {
                    for &e in &members {
                        large[e] = 1;
                    }
                } else {
                    small += 1;
                }
                component += 1;
            }
        }
    }
    if sidewinder_core::env::var_os("BUILD_PEAKS").is_some() {
        let arrays = n * 9 + g.n_edges() * 5 + bits.len() * 4;
        let stacks = stack.capacity() * 4 + dfs.capacity() * 8 + members.capacity() * std::mem::size_of::<usize>();
        eprintln!("car SCC scratch: {arrays} array bytes, {stacks} stack capacity bytes, {n} states");
    }
    let mut count = 0;
    for (e, &big) in large.iter().enumerate() {
        if big == 0 && (usable(g, e as u32 * 2) || usable(g, e as u32 * 2 + 1)) {
            bits[e / 32] |= 1 << (e % 32);
            count += 1;
        }
    }
    (bits, small, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Network;
    use sidewinder_core::car::CarWay;
    fn network(n: usize, cycle: bool) -> Graph {
        let mut b = Network::new(&vec![[0, 0]; n + 1]);
        for i in 0..n {
            b.edge(i as u32, if cycle { (i as u32 + 1) % n as u32 } else { i as u32 + 1 });
        }
        let mut g = b.build();
        g.car_ways = vec![
            CarWay {
                fwd: 30,
                bwd: 30,
                ..Default::default()
            };
            n
        ]
        .leak();
        g
    }
    #[test]
    fn separate_island_is_not_enclosed_and_each_landmass_has_a_main() {
        // Two independent chains: public(3)-private-public(1) and
        // public(2)-private-public(1), plus a standalone public island.
        let mut b = Network::new(&[[0, 0]; 12]);
        for (a, z) in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (6, 7), (7, 8), (8, 9), (9, 10), (10, 11)] {
            b.edge(a, z);
        }
        let mut g = b.build();
        let mut cars = vec![
            CarWay {
                fwd: 30,
                bwd: 30,
                ..Default::default()
            };
            10
        ];
        cars[3].flags = CAR_ENDS_ONLY;
        cars[7].flags = CAR_ENDS_ONLY;
        // Disconnect the final public edge at a barrier: its own landmass.
        let mut flags = g.node_flags.to_vec();
        flags[10] |= u32::from(N_BLOCKS_CAR);
        g.node_flags = flags.leak();
        g.car_ways = cars.leak();
        let (rows, areas, pieces) = ends(&g);
        assert_eq!((areas, pieces), (2, 2));
        assert_eq!(rows, [[3, 1], [4, 1], [7, 2], [8, 2]]);
    }
    #[test]
    fn blocked_dead_end_allows_only_turning_back() {
        let mut g = network(200, false);
        let mut flags = g.node_flags.to_vec();
        flags[200] |= u32::from(N_BLOCKS_CAR);
        g.node_flags = flags.leak();
        assert_eq!(islands(&g).2, 0);
        // A barrier in the middle still separates two small components.
        let mut flags = g.node_flags.to_vec();
        flags[100] |= u32::from(N_BLOCKS_CAR);
        g.node_flags = flags.leak();
        assert_eq!(islands(&g).2, 200);
    }
    #[test]
    fn threshold_counts_stretches_and_one_way_traps() {
        assert_eq!(islands(&network(199, false)).2, 199);
        assert_eq!(islands(&network(200, false)).2, 0);
        let mut g = network(200, false);
        g.car_ways = vec![
            CarWay {
                fwd: 30,
                bwd: 0,
                ..Default::default()
            };
            200
        ]
        .leak();
        assert_eq!(islands(&g).2, 200, "weakly connected one-way chain is not an SCC");
        let mut g = network(200, true);
        g.car_ways = vec![
            CarWay {
                fwd: 30,
                bwd: 0,
                ..Default::default()
            };
            200
        ]
        .leak();
        assert_eq!(islands(&g).2, 0);
        g.car_turn_bans = vec![[0, 2]].leak();
        let mut flags = g.node_flags.to_vec();
        flags[1] |= u32::from(N_CAR_BAN);
        g.node_flags = flags.leak();
        assert_eq!(islands(&g).2, 200, "one banned turn breaks the directed ring");
    }
    #[test]
    fn via_ban_breaks_a_ring_and_barriers_separate_components() {
        let mut g = network(200, true);
        g.car_ways = vec![
            CarWay {
                fwd: 30,
                bwd: 0,
                ..Default::default()
            };
            200
        ]
        .leak();
        let expanded = sidewinder_core::via_bans::expand(&[vec![0, 2, 4]], 400, |de| g.head(de), |de| g.out_arcs(g.head(de)).to_vec());
        let mut flags = g.node_flags.to_vec();
        for v in expanded.junctions {
            flags[v as usize] |= u32::from(N_CAR_BAN);
        }
        g.node_flags = flags.leak();
        g.car_via_states = expanded.states.leak();
        g.car_via_turns = expanded.turns.leak();
        assert_eq!(islands(&g).2, 200);
        let mut g = network(200, false);
        let mut flags = g.node_flags.to_vec();
        flags[100] |= u32::from(N_BLOCKS_CAR);
        g.node_flags = flags.leak();
        assert_eq!(islands(&g).2, 200);
    }
    #[test]
    fn enclosed_public_piece_joins_and_connects_private_areas() {
        let mut g = network(12, false);
        let mut cars = g.car_ways.to_vec();
        cars[8].flags = CAR_ENDS_ONLY;
        cars[10].flags = CAR_ENDS_ONLY;
        g.car_ways = cars.leak();
        let (rows, areas, pieces) = ends(&g);
        assert_eq!((areas, pieces), (1, 2));
        assert_eq!(rows, vec![[8, 1], [9, 1], [10, 1], [11, 1]]);
        let mut flags = g.node_flags.to_vec();
        flags[10] |= u32::from(N_BLOCKS_CAR);
        g.node_flags = flags.leak();
        let (_, areas, pieces) = ends(&g);
        assert_eq!((areas, pieces), (2, 1));
    }
}
