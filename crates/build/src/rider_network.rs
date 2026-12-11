//! Build-only rider connectivity for private streets (#92): each mode's
//! ends-only areas, which of its stretches are ends-only, and the islands of
//! its opened network. Today's rider topology, snapping index and sections
//! stay as they are: an older binary reads none of this.
use crate::mapped_arrays::Big;
use sidewinder_core::{
    cost,
    graph::{Graph, NONE},
    kinds::{N_BLOCKS_BIKE, N_BLOCKS_FOOT, N_PRIVATE_BIKE, N_PRIVATE_FOOT},
    rider_ends::{self, RIDER_BIKE, RIDER_FOOT},
    snap::Snapper,
};

/// What the build stores for one mode.
pub struct Mode {
    /// [stretch, area], sorted by stretch: ends-only stretches and the public
    /// pieces they (or private gates) enclose. Areas are numbered from 1.
    pub ends: Vec<[u32; 2]>,
    /// A bit per stretch: ends-only for the mode.
    pub end_bits: Vec<u32>,
    /// A bit per stretch: on an island of the mode's opened network (one
    /// that holds none of today's non-island streets).
    pub islands: Vec<u32>,
    pub areas: u32,
    pub enclosed: usize,
    pub gates: usize,
    pub open_gates: usize,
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

const UNUSABLE: u8 = 0;
const PUBLIC: u8 = 1;
const ENDS_ONLY: u8 = 2;

/// One mode's facts (`foot` false: bikes). Pieces are undirected, as the
/// car's `car_ends` are: permissions at a trip's ends are separate from
/// directional reachability. Barriers closed to the mode join nothing,
/// except a gate that's only private, which joins what's private behind it.
pub fn mode(g: &Graph, foot: bool) -> Mode {
    let n = g.n_edges();
    let (blocks, private, bit) = if foot {
        (N_BLOCKS_FOOT, N_PRIVATE_FOOT, RIDER_FOOT)
    } else {
        (N_BLOCKS_BIKE, N_PRIVATE_BIKE, RIDER_BIKE)
    };
    let public = |de: u32| if foot { cost::foot_usable(g, de) } else { cost::bike_usable(g, de) };
    let opened = |de: u32| {
        if foot {
            cost::opened_foot_usable(g, de)
        } else {
            cost::opened_bike_usable(g, de)
        }
    };
    let mut kind: Big<u8> = Big::zeroed(n);
    for (e, k) in kind.iter_mut().enumerate() {
        let e = e as u32;
        *k = if public(e * 2) || public(e * 2 + 1) {
            PUBLIC
        } else if rider_ends::rider_way(g, g.edge_way(e as usize)).is_some_and(|r| r.modes & bit != 0) && (opened(e * 2) || opened(e * 2 + 1)) {
            ENDS_ONLY
        } else {
            UNUSABLE
        };
    }
    let (blocks, private) = (u32::from(blocks), u32::from(private));
    let hard = |v: usize| g.node_flags[v] & blocks != 0 && g.node_flags[v] & private == 0;
    let gate = |v: usize| g.node_flags[v] & blocks != 0 && g.node_flags[v] & private != 0;
    let fresh = || {
        let mut p: Big<u32> = Big::zeroed(n);
        for (i, x) in p.iter_mut().enumerate() {
            *x = i as u32;
        }
        p
    };
    // Public pieces: joined where nothing closed or private stands between.
    let mut parent = fresh();
    for v in 0..g.n_nodes() {
        if hard(v) || gate(v) {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if kind[e as usize] == PUBLIC {
                match first {
                    Some(a) => join(&mut parent, a, e),
                    None => first = Some(e),
                }
            }
        }
    }
    let mut sizes: Big<u32> = Big::zeroed(n);
    for e in 0..n {
        if kind[e] == PUBLIC {
            let r = root(&mut parent, e as u32);
            sizes[r as usize] += 1;
        }
    }
    // Land: the opened network, private streets and gates included. Each has
    // its own largest public piece; an island can't be enclosed by another's.
    let mut land = fresh();
    for v in 0..g.n_nodes() {
        if hard(v) {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if kind[e as usize] != UNUSABLE {
                match first {
                    Some(a) => join(&mut land, a, e),
                    None => first = Some(e),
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
    // A public piece other than its land's main one, met by a private street
    // or a private gate, is enclosed by them: it joins their area.
    let mut enclosed: Big<u8> = Big::zeroed(n);
    let mut gates = 0;
    for v in 0..g.n_nodes() {
        if hard(v) {
            continue;
        }
        let arcs = g.out_arcs(v as u32);
        let at_gate = gate(v);
        gates += usize::from(at_gate);
        if !at_gate && !arcs.iter().any(|&de| kind[(de / 2) as usize] == ENDS_ONLY) {
            continue;
        }
        for &de in arcs {
            let e = (de / 2) as usize;
            if kind[e] == PUBLIC {
                let r = root(&mut parent, e as u32);
                if r != main[root(&mut land, e as u32) as usize] {
                    enclosed[r as usize] = 1;
                }
            }
        }
    }
    drop((land, main));
    let pieces = enclosed.iter().filter(|&&b| b != 0).count();
    let mut included: Big<u8> = Big::zeroed(n);
    for (e, include) in included.iter_mut().enumerate() {
        *include = u8::from(kind[e] == ENDS_ONLY || (kind[e] == PUBLIC && enclosed[root(&mut parent, e as u32) as usize] != 0));
    }
    drop(enclosed);
    // Areas: what's included, joined at junctions and at private gates.
    for v in 0..g.n_nodes() {
        if hard(v) {
            continue;
        }
        let mut first = None;
        for &de in g.out_arcs(v as u32) {
            let e = de / 2;
            if included[e as usize] != 0 {
                match first {
                    Some(a) => join(&mut parent, a, e),
                    None => first = Some(e),
                }
            }
        }
    }
    sizes.fill(0);
    let mut areas = 0;
    let mut ends = Vec::new();
    let words = n.div_ceil(32);
    let mut end_bits = vec![0u32; words];
    for (e, &include) in included.iter().enumerate() {
        if kind[e] == ENDS_ONLY {
            end_bits[e / 32] |= 1 << (e % 32);
        }
        if include != 0 {
            let r = root(&mut parent, e as u32) as usize;
            if sizes[r] == 0 {
                areas += 1;
                sizes[r] = areas;
            }
            ends.push([e as u32, sizes[r]]);
        }
    }
    drop((parent, sizes));
    // Islands of the opened network, joined as `snap::islands` joins them: a
    // gate opens only where it leads into an area; other barriers join
    // nothing. A component is an island unless it holds a stretch today's
    // network doesn't call one: private streets and enclosed pieces that
    // reach none of today's main streets (a closed base's) snap as today.
    let today = Snapper::new(g);
    let passes = |v: usize| !hard(v) && (!gate(v) || g.out_arcs(v as u32).iter().any(|&de| included[(de / 2) as usize] != 0));
    let open_gates = (0..g.n_nodes()).filter(|&v| gate(v) && passes(v)).count();
    let mut nodes = Big::filled(g.n_nodes(), 0u32);
    for (i, x) in nodes.iter_mut().enumerate() {
        *x = i as u32;
    }
    for e in 0..n {
        let (a, b) = (g.edge_from(e), g.edge_to(e));
        if kind[e] != UNUSABLE && passes(a as usize) && passes(b as usize) {
            let (a, b) = (root(&mut nodes, a), root(&mut nodes, b));
            if a != b {
                nodes[a as usize] = b;
            }
        }
    }
    let island_of = |e: usize, nodes: &mut [u32]| [g.edge_from(e), g.edge_to(e)].into_iter().find(|&v| passes(v as usize)).map(|v| root(nodes, v));
    let mut anchored: Big<u8> = Big::zeroed(g.n_nodes());
    for e in 0..n {
        if kind[e] == PUBLIC
            && !today.on_island(e as u32, foot)
            && let Some(r) = island_of(e, &mut nodes)
        {
            anchored[r as usize] = 1;
        }
    }
    let mut islands = vec![0u32; words];
    for e in 0..n {
        if kind[e] == UNUSABLE {
            continue;
        }
        if island_of(e, &mut nodes).is_none_or(|r| anchored[r as usize] == 0) {
            islands[e / 32] |= 1 << (e % 32);
        }
    }
    Mode {
        ends,
        end_bits,
        islands,
        areas,
        enclosed: pieces,
        gates,
        open_gates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Network;
    use sidewinder_core::graph::{self, W3_CLOSED, W3_PRIVATE};
    use sidewinder_core::kinds::N_BARRIER;
    use sidewinder_core::rider_ends::RiderWay;

    /// Keep `streets` as the build keeps a private street: closed to
    /// riders, its opened facts beside.
    fn private(g: &mut Graph, streets: &[u32]) {
        let mut ways: Vec<_> = g.ways_iter().collect();
        let mut riders = Vec::new();
        for &e in streets {
            let w = &mut ways[e as usize];
            riders.push(RiderWay {
                way: e,
                bike_priority: w.bike_priority,
                modes: RIDER_BIKE | RIDER_FOOT,
                flags: w.flags & (graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT),
                foot: w.foot,
                foot_priority: w.foot_priority,
                flags3: W3_PRIVATE,
                _pad: [0; 3],
            });
            w.flags = 0;
            w.foot = 0;
            w.bike_priority = 0.0;
            w.foot_priority = 0;
            w.flags3 = W3_CLOSED;
        }
        g.set_v4_ways(ways.leak());
        g.rider_ways = riders.leak();
    }

    const GATE: u16 = N_BARRIER | N_BLOCKS_BIKE | N_BLOCKS_FOOT | N_PRIVATE_BIKE | N_PRIVATE_FOOT;

    #[test]
    fn private_streets_and_what_they_enclose_make_an_area() {
        // Public detours e0-e3 round two private streets, e4 and e5, which
        // meet at a junction: one area. A public spur e6 off e5's far end is
        // reached only through them: enclosed, it joins the area.
        let mut n = Network::new(&[
            [0, 0],
            [0, 100_000],
            [10_000, 0],
            [20_000, 0],
            [20_000, 100_000],
            [10_000, -10_000],
            [30_000, -10_000],
        ]);
        for (a, b) in [(0, 1), (1, 2), (2, 4), (4, 3), (0, 2), (2, 5), (5, 6)] {
            n.edge(a, b);
        }
        let mut g = n.build();
        private(&mut g, &[4, 5]);
        for foot in [false, true] {
            let m = mode(&g, foot);
            assert_eq!(m.ends, vec![[4, 1], [5, 1], [6, 1]], "foot={foot}");
            assert_eq!((m.areas, m.enclosed), (1, 1));
            assert_eq!(m.end_bits, vec![(1 << 4) | (1 << 5)]);
        }
    }

    #[test]
    fn a_private_gate_encloses_what_only_it_reaches_but_not_a_through_street() {
        // A gate at 1 between e0 and e1; e1-e2 beyond it reach nothing else.
        // The rest of the map (e0, and a street e3-e5 west of it) is bigger.
        let gated = |through: bool| {
            let mut n = Network::new(&[
                [0, 0],
                [10_000, 0],
                [20_000, 0],
                [30_000, 0],
                [15_000, 30_000],
                [-10_000, 0],
                [-20_000, 0],
                [-30_000, 0],
            ]);
            n.edge(0, 1);
            n.edge(1, 2);
            n.edge(2, 3);
            for (a, b) in [(5, 0), (6, 5), (7, 6)] {
                n.edge(a, b);
            }
            if through {
                n.edge(0, 4);
                n.edge(4, 3);
            }
            n.flags[1] = GATE;
            n.build()
        };
        for foot in [false, true] {
            let m = mode(&gated(false), foot);
            assert_eq!(m.ends, vec![[1, 1], [2, 1]], "behind the gate, foot={foot}");
            assert_eq!((m.gates, m.open_gates), (1, 1));
            assert_eq!(m.islands, vec![0b11_1111], "a few stretches: islands still");
            // With a public way round, the gate is across a through street: no area.
            let m = mode(&gated(true), foot);
            assert!(m.ends.is_empty(), "foot={foot}");
            assert_eq!((m.gates, m.open_gates), (1, 0));
        }
        // A gate that's closed for another reason too joins nothing.
        let mut g = gated(false);
        let mut flags = g.node_flags.to_vec();
        flags[1] &= !u32::from(N_PRIVATE_BIKE);
        g.node_flags = flags.leak();
        assert!(mode(&g, false).ends.is_empty());
        assert_eq!(mode(&g, true).ends.len(), 2);
    }

    #[test]
    fn private_streets_no_public_street_reaches_are_an_island_however_many() {
        // Today's main network: a public street of 210 stretches along y=0.
        // A private estate of 210 stretches reached only through a private
        // gate (node `gate`) off its first junction, and another of 210 that
        // no street reaches at all, a closed base's.
        let long = 210;
        let mut nodes: Vec<[i32; 2]> = (0..=long).map(|i| [i * 1000, 0]).collect();
        let gate = nodes.len() as u32;
        nodes.push([0, -1000]);
        let linked = nodes.len() as u32;
        nodes.extend((0..=long).map(|i| [i * 1000, -2000]));
        let base = nodes.len() as u32;
        nodes.extend((0..=long).map(|i| [i * 1000, 50_000]));
        let mut n = Network::new(&nodes);
        for i in 0..long as u32 {
            n.edge(i, i + 1);
        }
        n.edge(0, gate);
        n.edge(gate, linked);
        let first = n.streets.len() as u32;
        for i in 0..long as u32 {
            n.edge(linked + i, linked + i + 1);
        }
        let closed = n.streets.len() as u32;
        for i in 0..long as u32 {
            n.edge(base + i, base + i + 1);
        }
        n.flags[gate as usize] = GATE;
        let mut g = n.build();
        // The gate's own way in (gate to `linked`) is private too.
        private(&mut g, &(first - 1..closed + long as u32).collect::<Vec<_>>());
        let island = |m: &Mode, e: u32| m.islands[e as usize / 32] & (1 << (e % 32)) != 0;
        for foot in [false, true] {
            let m = mode(&g, foot);
            assert!((first..closed).all(|e| !island(&m, e)), "behind a private gate: snapped to, foot={foot}");
            assert!(
                (closed..closed + long as u32).all(|e| island(&m, e)),
                "reached by no public street: an island, foot={foot}"
            );
            assert!((0..long as u32).all(|e| !island(&m, e)), "today's main streets, foot={foot}");
        }
    }
}
