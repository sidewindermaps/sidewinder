//! Walking sides and batched corner prices for the main search.
//! Defaults and graph format are unchanged.
//! Sides are relative to travel: 0 left, 1 right; 2 means no side.
use super::Snap;
use crate::{
    cost::{INF, Metric},
    geo,
    graph::{self, Graph},
    kinds,
};

pub const LEFT: u8 = 0;
pub const RIGHT: u8 = 1;
pub const UNSIDED: u8 = 2;
pub const UNKNOWN: u8 = 0;
pub const ATTACHED: u8 = 1;
pub const ABSENT: u8 = 2;

/// One byte per graph way, two two-bit facts, in original OSM way order.
/// Absent includes separately mapped sidewalks; unknown is never inferred absent.
#[derive(Clone)]
pub struct Facts {
    pub ways: Vec<u8>,
}
impl Facts {
    pub fn side(&self, g: &Graph, de: u32, side: u8) -> u8 {
        if side == UNSIDED {
            return UNKNOWN;
        }
        let physical = side ^ (de & 1) as u8;
        (self.ways[g.edge_way((de >> 1) as usize) as usize] >> (2 * physical)) & 3
    }
}

#[inline(always)]
pub fn sided(g: &Graph, de: u32) -> bool {
    g.way_is_sided_of(de)
}
pub(super) fn choices(g: &Graph, de: u32) -> &'static [u8] {
    if sided(g, de) { &[LEFT, RIGHT] } else { &[UNSIDED] }
}

/// Signed perpendicular distance from the original point to the snap's local
/// segment. Within 2 m of its line either side is allowed. Reversing travel
/// reverses left/right; latitude and the date line are handled in local metres.
pub fn snap_sides(g: &Graph, snap: &Snap, original: [f64; 2], de: u32) -> Vec<u8> {
    if !sided(g, de) {
        return vec![UNSIDED];
    }
    let pts = g.edge_points(snap.edge as usize);
    let i = (snap.seg as usize).min(pts.len() - 2);
    let a = [geo::to_deg(pts[i][0]), geo::to_deg(pts[i][1])];
    let b = [geo::to_deg(pts[i + 1][0]), geo::to_deg(pts[i + 1][1])];
    let kx = original[1].to_radians().cos() * 111_320.0;
    let v = [(geo::unwrap_longitude(a[0], b[0]) - a[0]) * kx, (b[1] - a[1]) * 110_540.0];
    let p = [(geo::unwrap_longitude(a[0], original[0]) - a[0]) * kx, (original[1] - a[1]) * 110_540.0];
    let distance = (v[0] * p[1] - v[1] * p[0]) / v[0].hypot(v[1]).max(1e-9);
    if distance.abs() <= 2.0 {
        vec![LEFT, RIGHT]
    } else {
        vec![u8::from(distance < 0.0) ^ (de & 1) as u8]
    }
}

/// A sided turn movement across a junction: incoming direction and side,
/// outgoing direction and side.
#[derive(Clone, Copy)]
pub(super) struct ArmMove {
    pub(super) incoming: u32,
    pub(super) from_side: u8,
    pub(super) outgoing: u32,
    pub(super) to_side: u8,
}

impl ArmMove {
    #[inline(always)]
    pub(super) fn new(incoming: u32, from_side: u8, outgoing: u32, to_side: u8) -> Self {
        Self {
            incoming,
            from_side,
            outgoing,
            to_side,
        }
    }
}

/// Corners are clockwise gaps after each outgoing arm. A crossing of arm i
/// connects corner i-1 to i. Unusable motor roads still count as arms.
pub fn turn(g: &Graph, m: &Metric, incoming: u32, from_side: u8, outgoing: u32, to_side: u8) -> f32 {
    movement(g, m, ArmMove::new(incoming, from_side, outgoing, to_side), None)
}

/// Arms crossed by a sided movement, for auditing crossings invisible in a
/// centreline geometry. Path-to-path moves retain the ordinary crossing ruler.
pub fn crossed_arms(g: &Graph, m: &Metric, incoming: u32, from_side: u8, outgoing: u32, to_side: u8) -> Vec<u32> {
    let mut arms = Vec::new();
    movement(g, m, ArmMove::new(incoming, from_side, outgoing, to_side), Some(&mut arms));
    arms
}

fn movement(g: &Graph, m: &Metric, mv: ArmMove, trace: Option<&mut Vec<u32>>) -> f32 {
    let ArmMove {
        incoming,
        from_side,
        outgoing,
        to_side,
    } = mv;
    let v = g.head(incoming);
    if g.node_flags[v as usize] & u32::from(kinds::N_BLOCKS_FOOT) != 0 && !m.gate_opens(v, incoming, outgoing) {
        return INF;
    }
    if !sided(g, incoming) && !sided(g, outgoing) {
        return m.turn(incoming, outgoing);
    }
    let mut arms = g.out_arcs(v).to_vec();
    arms.sort_by(|a, b| g.bearing_out(*a).total_cmp(&g.bearing_out(*b)).then(a.cmp(b)));
    let n = arms.len();
    let i = arms.iter().position(|&a| a == incoming ^ 1).unwrap();
    let j = arms.iter().position(|&a| a == outgoing).unwrap();
    // A road's dead end is not permission to cross it. A walker can reverse
    // on the same physical side, unlike a car's U-turn.
    if n == 1 {
        return if from_side != to_side { 0.0 } else { INF };
    }
    let before = (i + n - 1) % n;
    let after = (j + n - 1) % n;
    let from = match from_side {
        LEFT => vec![i],
        RIGHT => vec![before],
        _ => vec![i, before],
    };
    let to = match to_side {
        LEFT => vec![after],
        RIGHT => vec![j],
        _ => vec![j, after],
    };
    let midblock = n == 2 && arms.iter().all(|&a| sided(g, a)) && g.node_flags[v as usize] & u32::from(kinds::N_CROSSING) == 0;
    let signals = m.turn_signals(v, incoming, outgoing);
    let costs: Vec<_> = arms
        .iter()
        .map(|&a| {
            if !sided(g, a) || !m.p.turns {
                0.0
            } else if signals {
                m.p.cross_busy_light
            } else if g.way_level_of(a) == kinds::BUSY {
                m.p.cross_busy
            } else {
                m.p.cross_moderate
            }
        })
        .collect();
    let mut best = INF;
    let mut chosen = None;
    for &a in &from {
        for &b in &to {
            if a == b {
                return 0.0;
            }
            if midblock {
                continue;
            }
            let mut cw = 0.0;
            let mut k = a;
            while k != b {
                k = (k + 1) % n;
                cw += costs[k];
            }
            let mut ccw = 0.0;
            let mut k = a;
            while k != b {
                ccw += costs[k];
                k = (k + n - 1) % n;
            }
            if cw.min(ccw) < best {
                best = cw.min(ccw);
                chosen = Some((a, b, cw <= ccw));
            }
        }
    }
    if let (Some(trace), Some((a, b, clockwise))) = (trace, chosen) {
        let mut k = a;
        while k != b {
            let arm = if clockwise {
                k = (k + 1) % n;
                arms[k]
            } else {
                let arm = arms[k];
                k = (k + n - 1) % n;
                arm
            };
            if sided(g, arm) {
                trace.push(arm);
            }
        }
    }
    best
}

/// Per-side evidence is separate from search topology. The sidecar supplies
/// it today; a graph section can implement this interface without search edits.
pub trait Source: Send + Sync {
    fn side(&self, g: &Graph, de: u32, side: u8) -> u8;
}

/// The graph's own `way_sides` section: the sidecar's layout, read in
/// place. A map without it reads unknown, as before.
pub struct MapFacts;
impl Source for MapFacts {
    fn side(&self, g: &Graph, de: u32, side: u8) -> u8 {
        if side == UNSIDED {
            return UNKNOWN;
        }
        let (left, right) = g.way_sides(g.edge_way((de >> 1) as usize));
        match if side ^ (de & 1) as u8 == LEFT { left } else { right } {
            graph::Side::Attached => ATTACHED,
            graph::Side::Absent => ABSENT,
            graph::Side::Unknown => UNKNOWN,
        }
    }
}
impl Source for Facts {
    fn side(&self, g: &Graph, de: u32, side: u8) -> u8 {
        Facts::side(self, g, de, side)
    }
}

#[inline]
pub(super) fn offset(g: &Graph) -> u32 {
    (g.n_edges() * 2 + g.via_states.len()) as u32
}
#[inline]
pub(super) fn id(g: &Graph, de: u32, side: u8) -> u32 {
    de + if side == RIGHT { offset(g) } else { 0 }
}
#[inline]
pub(crate) fn decode(g: &Graph, state: u32) -> (u32, u8) {
    let offset = offset(g);
    let de = if state >= offset { state - offset } else { state };
    (de, if !sided(g, de) { UNSIDED } else { u8::from(state >= offset) })
}
#[inline]
pub(crate) fn factor(m: &Metric, de: u32, side: u8) -> f32 {
    // An attached source (a sidecar) wins; otherwise the map's own section.
    let facts = |de, side| match &m.side_source {
        Some(f) => f.side(m.g, de, side),
        None => MapFacts.side(m.g, de, side),
    };
    if m.p.absent_side_factor != 1.0 && facts(de, side) == ABSENT {
        m.p.absent_side_factor
    } else {
        1.0
    }
}

/// Evaluates the side-aware turn/crossing cost between two consecutive pieces
/// on a sided walk route (`!route.sides.is_empty()`).
pub(crate) fn turn_cost(g: &Graph, m: &Metric, incoming: u32, from_side: u8, outgoing: u32, to_side: u8) -> f32 {
    if from_side == UNSIDED && to_side == UNSIDED {
        return m.turn(incoming, outgoing);
    }
    let v = g.head(incoming);
    let arcs = g.out_arcs(v);
    let Some(i) = arcs.iter().position(|&a| a == incoming ^ 1) else {
        return 0.0;
    };
    let Some(j) = arcs.iter().position(|&a| a == outgoing) else {
        return 0.0;
    };
    let ring = Ring::new(g, m, v);
    let cost = ring.turn(
        g,
        m,
        ArmMove {
            incoming,
            from_side,
            outgoing,
            to_side,
        },
        i,
        j,
    );
    if cost.is_finite() { cost } else { 0.0 }
}

/// Sorted once per visited junction, with prefix prices for both movement
/// controls. Positions are indexed in out_arcs order so expansion/ties retain
/// the original ordering. f64 prefixes avoid cancellation on long rings.
pub(super) struct Ring {
    positions: Small<u32, ARMS>,
    prefix: Small<[f64; 2], { ARMS + 1 }>,
    midblock: bool,
    blocked: bool,
}

/// Arms a ring keeps in place; a junction with more (rare) spills to the heap.
const ARMS: usize = 8;

/// Up to N values in place, or more on the heap.
enum Small<T, const N: usize> {
    Inline(u8, [T; N]),
    Heap(Vec<T>),
}
impl<T: Copy + Default, const N: usize> Small<T, N> {
    fn new(len: usize) -> Self {
        if len <= N {
            Small::Inline(len as u8, [T::default(); N])
        } else {
            Small::Heap(vec![T::default(); len])
        }
    }
    fn bytes(&self) -> usize {
        match self {
            Small::Inline(..) => 0,
            Small::Heap(v) => v.capacity() * std::mem::size_of::<T>(),
        }
    }
}
impl<T, const N: usize> std::ops::Deref for Small<T, N> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Small::Inline(len, a) => &a[..*len as usize],
            Small::Heap(v) => v,
        }
    }
}
impl<T, const N: usize> std::ops::DerefMut for Small<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Small::Inline(len, a) => &mut a[..*len as usize],
            Small::Heap(v) => v,
        }
    }
}

impl Ring {
    pub(super) fn new(g: &Graph, m: &Metric, v: u32) -> Self {
        let arcs = g.out_arcs(v);
        let mut order = Small::<usize, ARMS>::new(arcs.len());
        for (i, o) in order.iter_mut().enumerate() {
            *o = i;
        }
        order.sort_unstable_by(|&a, &b| g.bearing_out(arcs[a]).total_cmp(&g.bearing_out(arcs[b])).then(arcs[a].cmp(&arcs[b])));
        let mut positions = Small::new(arcs.len());
        let mut prefix = Small::<[f64; 2], { ARMS + 1 }>::new(arcs.len() + 1);
        for (i, &j) in order.iter().enumerate() {
            positions[j] = i as u32;
            let a = arcs[j];
            let mut price = [0.0, 0.0];
            if m.p.turns && sided(g, a) {
                price = [
                    f64::from(if g.way_level_of(a) == kinds::BUSY {
                        m.p.cross_busy
                    } else {
                        m.p.cross_moderate
                    }),
                    f64::from(m.p.cross_busy_light),
                ];
            }
            let prev = prefix[i];
            prefix[i + 1] = [prev[0] + price[0], prev[1] + price[1]];
        }
        Self {
            positions,
            prefix,
            midblock: arcs.len() == 2 && arcs.iter().all(|&a| sided(g, a)) && g.node_flags[v as usize] & u32::from(kinds::N_CROSSING) == 0,
            blocked: g.node_flags[v as usize] & u32::from(kinds::N_BLOCKS_FOOT) != 0,
        }
    }
    pub(super) fn bytes(&self) -> usize {
        self.positions.bytes() + self.prefix.bytes()
    }
    /// i and j are the incoming reverse arm and outgoing arm's out_arcs indices.
    #[inline]
    pub(super) fn turn(&self, g: &Graph, m: &Metric, mv: ArmMove, i: usize, j: usize) -> f32 {
        let ArmMove {
            incoming,
            from_side: from,
            outgoing,
            to_side: to,
        } = mv;
        if self.blocked && !m.gate_opens(g.head(incoming), incoming, outgoing) {
            return INF;
        }
        if from == UNSIDED && to == UNSIDED {
            return m.turn(incoming, outgoing);
        }
        let n = self.positions.len();
        if n == 1 {
            return if from != to { 0.0 } else { INF };
        }
        let (i, j) = (self.positions[i] as usize, self.positions[j] as usize);
        let before = (i + n - 1) % n;
        let after = (j + n - 1) % n;
        let starts = match from {
            LEFT => [i, i],
            RIGHT => [before, before],
            _ => [i, before],
        };
        let ends = match to {
            LEFT => [after, after],
            RIGHT => [j, j],
            _ => [j, after],
        };
        let lit = usize::from(m.turn_signals(g.head(incoming), incoming, outgoing));
        let total = self.prefix[n][lit];
        let mut best = INF;
        for a in starts {
            for b in ends {
                if a == b {
                    return 0.0;
                }
                if self.midblock {
                    continue;
                }
                let span = (self.prefix[b + 1][lit] - self.prefix[a + 1][lit]).abs();
                best = best.min(span.min(total - span) as f32);
            }
        }
        best
    }
}

/// Request-local prices: never reused with a different metric or graph.
#[derive(Default)]
pub(super) struct Rings {
    rings: crate::matching::Nodes<Ring>,
    allocated: usize,
}
impl Rings {
    pub(super) fn reset(&mut self) {
        self.rings.clear();
        self.allocated = 0;
    }
    pub(super) fn at(&mut self, g: &Graph, m: &Metric, v: u32) -> &Ring {
        self.rings.entry(v).or_insert_with(|| {
            let ring = Ring::new(g, m, v);
            self.allocated += ring.bytes();
            ring
        })
    }
    pub(super) fn bytes(&self) -> usize {
        self.allocated + self.rings.capacity() * (std::mem::size_of::<(u32, Ring)>() + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{Found, Search, SearchStopped};
    use crate::{
        cost::Params,
        test_support::{Network, at},
    };
    use anyhow::{Result, ensure};
    fn run(search: &mut Search, g: &Graph, m: &Metric, facts: &Facts, ends: [(&Snap, [f64; 2]); 2], factor: f32) -> Result<Option<Found>> {
        ensure!(m.p.foot, "walking only");
        let mut m = m.clone().with_side_source(std::sync::Arc::new(facts.clone()));
        m.p.sides = true;
        m.p.absent_side_factor = factor;
        let a = Snap {
            original: Some(ends[0].1),
            ..*ends[0].0
        };
        let b = Snap {
            original: Some(ends[1].1),
            ..*ends[1].0
        };
        Ok(search.route(g, &m, &a, &b))
    }
    fn road(n: &mut Network, a: u32, b: u32, level: u8) {
        let s = n.edge(a, b);
        s.way.level = level;
        s.way.road_class = kinds::RoadClass::Secondary as u8;
    }
    fn turn(g: &Graph, m: &Metric, incoming: u32, from: u8, outgoing: u32, to: u8) -> f32 {
        let arcs = g.out_arcs(g.head(incoming));
        let i = arcs.iter().position(|&a| a == incoming ^ 1).unwrap();
        let j = arcs.iter().position(|&a| a == outgoing).unwrap();
        let actual = Ring::new(g, m, g.head(incoming)).turn(g, m, ArmMove::new(incoming, from, outgoing, to), i, j);
        assert_eq!(actual, super::turn(g, m, incoming, from, outgoing, to));
        actual
    }
    fn metric(g: &Graph) -> Metric<'_> {
        Metric::new(g, Params::builtin("walk-chill", None).unwrap())
    }
    fn facts(g: &Graph) -> Facts {
        Facts { ways: vec![0; g.n_ways()] }
    }
    fn cross(flags: u16) -> Graph {
        let mut n = Network::new(&[[0, 0], [-10000, 0], [10000, 0], [0, 10000], [0, -10000]]);
        road(&mut n, 1, 0, kinds::BUSY);
        road(&mut n, 0, 2, kinds::BUSY);
        road(&mut n, 0, 3, kinds::MODERATE);
        road(&mut n, 0, 4, kinds::QUIET);
        n.flags[0] = flags;
        n.build()
    }
    #[test]
    fn the_maps_way_sides_section_reads_as_the_sidecar_does() {
        let mut g = cross(0);
        // Every combination of left and right, plus a future bit (unknown).
        let bytes: Vec<u8> = (0..g.n_ways() as u8)
            .map(|i| [0b0110, 0b1001, 0b0001, 0b1000, 0b0001_0110][i as usize % 5])
            .collect();
        let sidecar = Facts {
            ways: bytes.iter().map(|&b| if b & 0xf0 != 0 { 0 } else { b }).collect(),
        };
        g.way_sides = Box::leak(bytes.into_boxed_slice());
        for de in 0..g.n_edges() as u32 * 2 {
            for side in [LEFT, RIGHT, UNSIDED] {
                assert_eq!(MapFacts.side(&g, de, side), sidecar.side(&g, de, side), "direction {de} side {side}");
            }
        }
        // Without an attached source, the absent-side price reads the map.
        let mut m = metric(&g);
        m.p.absent_side_factor = 1.5;
        for de in 0..g.n_edges() as u32 * 2 {
            for side in [LEFT, RIGHT] {
                let want = if sidecar.side(&g, de, side) == ABSENT { 1.5 } else { 1.0 };
                assert_eq!(factor(&m, de, side), want);
            }
        }
    }
    #[test]
    fn cross_prices_side_street_and_cheaper_way_round() {
        let g = cross(0);
        let m = metric(&g);
        assert_eq!(turn(&g, &m, 0, LEFT, 2, LEFT), 40.0); // north mouth
        assert_eq!(turn(&g, &m, 0, RIGHT, 2, RIGHT), 0.0); // south quiet mouth
        assert_eq!(turn(&g, &m, 0, LEFT, 4, LEFT), 0.0); // NW corner
        assert_eq!(turn(&g, &m, 0, RIGHT, 4, LEFT), 120.0); // cross west arm
        assert_eq!(turn(&g, &m, 0, LEFT, 2, RIGHT), 120.0); // south route, not 40+120 north
        assert_eq!(turn(&g, &m, 0, LEFT, 1, RIGHT), 0.0); // reverse on same side
        assert_eq!(crossed_arms(&g, &m, 0, LEFT, 2, LEFT), vec![4]);
        assert!(crossed_arms(&g, &m, 0, RIGHT, 2, RIGHT).is_empty());
    }
    #[test]
    fn t_and_footway_meeting_busy_road() {
        for footway in [false, true] {
            let mut n = Network::new(&[[0, 0], [-10000, 0], [10000, 0], [0, 10000]]);
            road(&mut n, 1, 0, kinds::BUSY);
            road(&mut n, 0, 2, kinds::BUSY);
            let s = n.edge(0, 3);
            s.way.road_class = if footway {
                kinds::RoadClass::Footway as u8
            } else {
                kinds::RoadClass::Residential as u8
            };
            let g = n.build();
            let m = metric(&g);
            assert_eq!(turn(&g, &m, 0, LEFT, 2, LEFT), 0.0);
            assert_eq!(turn(&g, &m, 0, RIGHT, 4, UNSIDED), 120.0);
            assert_eq!(turn(&g, &m, 0, LEFT, 4, UNSIDED), 0.0);
            assert_eq!(turn(&g, &m, 5, UNSIDED, 2, LEFT), 0.0);
            assert_eq!(turn(&g, &m, 5, UNSIDED, 2, RIGHT), 120.0);
        }
    }
    #[test]
    fn crossing_node_and_unmapped_midblock() {
        for flags in [0, kinds::N_CROSSING, kinds::N_CROSSING | kinds::N_SIGNALS] {
            let mut n = Network::new(&[[-10000, 0], [0, 0], [10000, 0]]);
            road(&mut n, 0, 1, kinds::BUSY);
            road(&mut n, 1, 2, kinds::BUSY);
            n.flags[1] = flags;
            let g = n.build();
            let m = metric(&g);
            assert_eq!(turn(&g, &m, 0, LEFT, 2, LEFT), 0.0);
            let want = if flags == 0 {
                INF
            } else if flags & kinds::N_SIGNALS != 0 {
                0.0
            } else {
                120.0
            };
            assert_eq!(turn(&g, &m, 0, LEFT, 2, RIGHT), want);
            assert_eq!(turn(&g, &m, 0, LEFT, 1, LEFT), want);
            assert_eq!(turn(&g, &m, 0, LEFT, 1, RIGHT), 0.0);
        }
    }
    #[test]
    fn node_and_traversed_crossing_way_signals_only() {
        let g = cross(kinds::N_SIGNALS);
        let m = metric(&g);
        assert_eq!(turn(&g, &m, 0, RIGHT, 4, LEFT), 0.0);
        for used in [false, true] {
            let mut n = Network::new(&[[0, 0], [-10000, 0], [10000, 0], [0, 10000], [0, -10000]]);
            road(&mut n, 1, 0, kinds::BUSY);
            road(&mut n, 0, 2, kinds::BUSY);
            for end in [3, 4] {
                let s = n.edge(0, end);
                s.way.road_class = kinds::RoadClass::Footway as u8;
                s.way.flags2 = graph::W2_CROSSING;
                if (end == 3) == used {
                    s.way.flags2 |= graph::W2_CROSSING_SIGNALS;
                }
            }
            n.flags[0] = kinds::N_CROSSING;
            let g = n.build();
            let m = metric(&g);
            assert_eq!(turn(&g, &m, 0, RIGHT, 4, UNSIDED), if used { 0.0 } else { 120.0 });
            assert_eq!(turn(&g, &m, 5, UNSIDED, 6, UNSIDED), m.turn(5, 6));
        }
    }
    #[test]
    fn divided_road_charges_each_carriageway() {
        let mut n = Network::new(&[
            [0, 0],
            [2000, 0],
            [0, 10000],
            [0, -10000],
            [2000, 10000],
            [2000, -10000],
            [-10000, 0],
            [12000, 0],
        ]);
        road(&mut n, 2, 0, kinds::BUSY);
        road(&mut n, 0, 3, kinds::BUSY);
        road(&mut n, 5, 1, kinds::BUSY);
        road(&mut n, 1, 4, kinds::BUSY);
        for (a, b) in [(6, 0), (0, 1), (1, 7)] {
            n.edge(a, b).way.road_class = kinds::RoadClass::Footway as u8;
        }
        n.flags[0] = kinds::N_CROSSING;
        n.flags[1] = kinds::N_CROSSING;
        let g = n.build();
        let m = metric(&g);
        assert_eq!(turn(&g, &m, 8, UNSIDED, 10, UNSIDED) + turn(&g, &m, 10, UNSIDED, 12, UNSIDED), 240.0);
        assert_eq!(turn(&g, &m, 0, LEFT, 10, UNSIDED), 0.0);
        assert_eq!(turn(&g, &m, 0, RIGHT, 10, UNSIDED), 120.0);
    }
    #[test]
    fn snapped_side_and_same_edge_cannot_teleport() {
        let mut n = Network::new(&[[0, 0], [10000, 0]]);
        road(&mut n, 0, 1, kinds::BUSY);
        let g = n.build();
        let m = metric(&g);
        let f = facts(&g);
        let a = at(&g, 0, 0.2);
        let b = at(&g, 0, 0.8);
        assert_eq!(snap_sides(&g, &a, [a.point[0], 0.0001], 0), vec![LEFT]);
        assert_eq!(snap_sides(&g, &a, [a.point[0], 0.0001], 1), vec![RIGHT]);
        assert_eq!(snap_sides(&g, &a, a.point, 0), vec![LEFT, RIGHT]);
        let mut s = Search::new(&g);
        assert!(
            run(&mut s, &g, &m, &f, [(&a, [a.point[0], 0.0001]), (&b, [b.point[0], -0.0001])], 1.0)
                .unwrap()
                .is_none()
        );
        let r = run(&mut s, &g, &m, &f, [(&a, [a.point[0], 0.0001]), (&b, [b.point[0], 0.0001])], 1.0)
            .unwrap()
            .unwrap();
        assert!(r.same_edge);
        assert_eq!(r.sides, vec![LEFT]);
    }
    #[test]
    fn reverse_side_facts() {
        let g = cross(0);
        let mut f = facts(&g);
        f.ways[0] = ATTACHED | (ABSENT << 2);
        assert_eq!(f.side(&g, 0, LEFT), ATTACHED);
        assert_eq!(f.side(&g, 1, LEFT), ABSENT);
    }
    /// Bellman-Ford with explicit virtual endpoints, f64 accumulation, and no
    /// production heap, A*, state ids, pages or predecessor reconstruction.
    fn oracle(g: &Graph, m: &Metric, a: &Snap, b: &Snap, points: [[f64; 2]; 2], facts: &Facts, factor: f32) -> f64 {
        let states: Vec<_> = (0..g.n_edges() as u32 * 2)
            .flat_map(|de| choices(g, de).iter().map(move |&side| (de, side)))
            .collect();
        let source = states.len();
        let target = source + 1;
        let weight = |de, side| f64::from(m.weight(de)) * if facts.side(g, de, side) == ABSENT { f64::from(factor) } else { 1.0 };
        let mut arcs = Vec::new();
        for (i, &(de, side)) in states.iter().enumerate() {
            if !m.usable(de) {
                continue;
            }
            if de / 2 == a.edge && snap_sides(g, a, points[0], de).contains(&side) {
                arcs.push((source, i, weight(de, side) * if de % 2 == 0 { 1.0 - a.frac } else { a.frac }));
                if a.edge == b.edge
                    && snap_sides(g, b, points[1], de).contains(&side)
                    && ((de % 2 == 0 && b.frac >= a.frac) || (de % 2 == 1 && b.frac <= a.frac))
                {
                    arcs.push((source, target, weight(de, side) * (b.frac - a.frac).abs()));
                }
            }
            for (j, &(out, os)) in states.iter().enumerate() {
                if g.head(de) != g.tail(out) || !m.usable(out) {
                    continue;
                }
                let t = f64::from(super::turn(g, m, de, side, out, os));
                arcs.push((i, j, t + weight(out, os)));
                if out / 2 == b.edge && snap_sides(g, b, points[1], out).contains(&os) {
                    arcs.push((i, target, t + weight(out, os) * if out % 2 == 0 { b.frac } else { 1.0 - b.frac }));
                }
            }
        }
        let mut dist = vec![f64::INFINITY; target + 1];
        dist[source] = 0.0;
        for _ in 0..dist.len() {
            let mut changed = false;
            for &(a, b, w) in &arcs {
                if dist[a] + w < dist[b] {
                    dist[b] = dist[a] + w;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        dist[target]
    }
    #[test]
    fn astar_matches_independent_expanded_network_oracle() {
        let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [0, 10000], [10000, 10000], [20000, 10000]]);
        for (a, b, lv) in [(0, 1, 2), (1, 2, 2), (0, 3, 0), (1, 4, 1), (2, 5, 0), (3, 4, 0), (4, 5, 2)] {
            road(&mut n, a, b, lv);
        }
        n.flags[4] = kinds::N_CROSSING | kinds::N_SIGNALS;
        let g = n.build();
        let mut f = facts(&g);
        f.ways[0] = ATTACHED | (ABSENT << 2);
        let mut search = Search::new(&g);
        for model in ["walk-chill", "walk-explore", "walk-direct", "walk-blank"] {
            let m = Metric::new(&g, Params::builtin(model, None).unwrap());
            for e in 0..g.n_edges() as u32 {
                for other in 0..g.n_edges() as u32 {
                    for factor in [1.0, 1.5] {
                        for delta in [-0.00005, 0.0, 0.00005] {
                            let a = at(&g, e, 0.23);
                            let b = at(&g, other, 0.71);
                            let points = [[a.point[0], a.point[1] + delta], [b.point[0], b.point[1] - delta]];
                            let expected = oracle(&g, &m, &a, &b, points, &f, factor);
                            let result = run(&mut search, &g, &m, &f, [(&a, points[0]), (&b, points[1])], factor).unwrap();
                            let mut sm = m.clone().with_side_source(std::sync::Arc::new(f.clone()));
                            sm.p.sides = true;
                            sm.p.absent_side_factor = factor;
                            let sa = Snap {
                                original: Some(points[0]),
                                ..a
                            };
                            let sb = Snap {
                                original: Some(points[1]),
                                ..b
                            };
                            let mut forward = crate::search::Tree::new(&g);
                            let mut backward = crate::search::Tree::new(&g);
                            forward.forward(&g, &sm, &sa, sb.point, 1e6);
                            backward.backward(&g, &sm, &sb, sa.point, 1e6);
                            let penalized = search.route_penalized(&g, &sm, &sa, &sb, &std::collections::HashSet::new());
                            let corridor = search.route_corridor(&g, &sm, &sa, &sb, |_| 0.0);
                            for actual in [
                                forward.to_point(&g, &sm, &sb).map(|x| x.0),
                                backward.from_point(&g, &sm, &sa).map(|x| x.0),
                                penalized.map(|r| r.weight),
                                corridor.map(|r| r.weight),
                            ] {
                                if expected.is_infinite() {
                                    assert!(actual.is_none());
                                } else {
                                    assert!(
                                        (f64::from(actual.unwrap()) - expected).abs() < 0.002,
                                        "tree/closure {model} {e} -> {other}: {actual:?} vs {expected}"
                                    );
                                }
                            }

                            if expected.is_infinite() {
                                assert!(result.is_none());
                            } else {
                                let actual = result.unwrap();
                                assert!(
                                    (f64::from(actual.weight) - expected).abs() < 0.002,
                                    "{model}: {e} to {other}: {} vs {expected}",
                                    actual.weight
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn respects_barriers_cancellation_and_bike_boundary() {
        let g = cross(kinds::N_BLOCKS_FOOT);
        let m = metric(&g);
        assert!(turn(&g, &m, 0, LEFT, 2, LEFT).is_infinite());
        let f = facts(&g);
        let a = at(&g, 0, 0.5);
        let b = at(&g, 1, 0.5);
        let mut s = Search::new(&g);
        s.control.max_settled = 0;
        assert!(run(&mut s, &g, &m, &f, [(&a, a.point), (&b, b.point)], 1.0).unwrap().is_none());
        assert_eq!(s.stopped, Some(SearchStopped::Exhausted));
        let bike = Metric::new(&g, Params::builtin("safer", None).unwrap());
        assert!(run(&mut s, &g, &bike, &f, [(&a, a.point), (&b, b.point)], 1.0).is_err());
    }

    /// The walking invariant the hierarchy's unsided estimate rests on:
    /// for every walking model, a side's factor is never under 1 and no corner or crossing between
    /// side's factor is never under 1 and no corner or crossing between
    /// sides costs less than nothing, at every junction of these fixtures
    /// (a cross, a T, a divided road, signals and crossings), every side
    /// mapped absent or attached; and a model whose absent side would cost
    /// less than its street is refused, or gets no potential.
    #[test]
    fn sides_only_ever_raise_a_walks_cost() {
        let mut graphs = vec![cross(0), cross(kinds::N_SIGNALS), cross(kinds::N_CROSSING), cross(kinds::N_BLOCKS_FOOT)];
        let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [0, 10000], [10000, 10000], [20000, 10000]]);
        for (a, b, lv) in [(0, 1, 2), (1, 2, 2), (0, 3, 0), (1, 4, 1), (2, 5, 0), (3, 4, 0), (4, 5, 2)] {
            road(&mut n, a, b, lv);
        }
        n.flags[4] = kinds::N_CROSSING | kinds::N_SIGNALS;
        graphs.push(n.build());
        let mut checked = 0;
        for g in &graphs {
            for bits in [0u8, ABSENT | (ABSENT << 2), ATTACHED | (ABSENT << 2)] {
                let f = Facts { ways: vec![bits; g.n_ways()] };
                for model in ["walk-chill", "walk-explore", "walk-direct", "walk-blank"] {
                    for absent in [1.0, 1.5, 3.5] {
                        let mut m = Metric::new(g, Params::builtin(model, None).unwrap()).with_side_source(std::sync::Arc::new(f.clone()));
                        m.p.sides = true;
                        m.p.absent_side_factor = absent;
                        for de in 0..g.n_edges() as u32 * 2 {
                            for side in [LEFT, RIGHT, UNSIDED] {
                                assert!(factor(&m, de, side) >= 1.0, "{model} {absent}: {de} side {side}");
                            }
                            for &out in g.out_arcs(g.head(de)) {
                                for &from in choices(g, de) {
                                    for &to in choices(g, out) {
                                        let t = turn(g, &m, de, from, out, to);
                                        assert!(t >= 0.0, "{model}: {de} side {from} -> {out} side {to}: {t}");
                                        checked += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 1000, "{checked}");
        // An absent side cheaper than its street is never a model.
        assert!(Params::builtin("walk-direct", Some(r#"{"absent_side_factor": 0.5}"#)).is_err());
        let g = cross(0);
        let mut m = Metric::new(&g, Params::builtin("walk-direct", None).unwrap());
        m.p.sides = true;
        m.p.absent_side_factor = 0.5;
        assert!(!m.bounded_by_potential());
        m.p.absent_side_factor = 1.0;
        assert!(m.bounded_by_potential());
    }
}

impl<const LABELS: bool> super::TreeSearch<LABELS> {
    /// Unlike a zero-cost seed, a costly seed cannot be recognized by a
    /// negative subtraction. Keep direct partial stretches separate from
    /// arrivals, and consider every seed on the target stretch (including a
    /// seed that lost at both ends but wins in the middle).
    pub(super) fn labelled_point(&self, g: &Graph, m: &Metric, s: &Snap, backward: bool) -> Option<((f32, f32, f32), u32)> {
        let data = self.seeds.as_ref()?;
        let mut best: Option<((f32, f32, f32), u32)> = None;
        let mut offer = |c: f32, l: f32, t: f32, index: u32| {
            if index != super::NONE && c.is_finite() && c >= 0.0 && best.is_none_or(|b| c < b.0.0) {
                best = Some(((c, l.max(0.0), t.max(0.0)), data.seeds[index as usize].label));
            }
        };
        let car = m.is_car();
        let via = (!m.sided() && m.has_via_bans()).then(|| g.via_tables(car));
        let car_prefers_turns = car && (m.p.car_turn_extra != 0.0 || m.p.car_bend_extra != 0.0);
        let states = |de, side| -> Vec<u32> {
            if m.sided() {
                vec![id(g, de, side)]
            } else if let Some(via) = via {
                via.states::<true>(de).collect()
            } else {
                vec![de]
            }
        };
        let el = g.edge_len(s.edge as usize);
        for de in [s.edge * 2, s.edge * 2 + 1] {
            if !m.usable(de) || (car && !self.active_car_ends.admits(g, de)) {
                continue;
            }
            let before = if de & 1 == 0 { s.frac } else { 1.0 - s.frac };
            let share = if backward { 1.0 - before } else { before };
            let v = if backward { g.head(de) } else { g.tail(de) };
            let arcs = g.out_arcs(v);
            let ring = m.sided().then(|| Ring::new(g, m, v));
            let own = arcs.iter().position(|&a| a == if backward { de ^ 1 } else { de }).unwrap();
            let endpoint_sides = if m.sided() {
                snap_sides(g, s, s.original.unwrap_or(s.point), de)
            } else {
                vec![UNSIDED]
            };
            for side in endpoint_sides {
                let w = m.weight(de) * if m.sided() { factor(m, de, side) } else { 1.0 };
                for (index, seed) in data.seeds.iter().enumerate().filter(|(_, seed)| seed.snap.edge == s.edge) {
                    if m.sided() && !snap_sides(g, &seed.snap, seed.snap.original.unwrap_or(seed.snap.point), de).contains(&side) {
                        continue;
                    }
                    let seed_before = if de & 1 == 0 { seed.snap.frac } else { 1.0 - seed.snap.frac };
                    let distance = if backward { seed_before - before } else { before - seed_before };
                    if distance >= 0.0 {
                        let initial = if backward { seed_before } else { 1.0 - seed_before };
                        offer(
                            seed.cost + super::portion(w, initial) - super::portion(w, 1.0 - share),
                            super::portion(el, initial) - super::portion(el, 1.0 - share),
                            seed.seconds + super::portion(m.seconds(de), initial) - super::portion(m.seconds(de), 1.0 - share),
                            index as u32,
                        );
                    }
                }
                for state in states(de, side) {
                    // Backward queries start with no via-ban history.
                    if backward && via.is_some() && state != de {
                        continue;
                    }
                    let (index, direct) = data.labels.get(state);
                    if !direct {
                        let (d, l, t) = self.state.get(state);
                        offer(
                            d - super::portion(w, 1.0 - share),
                            l - super::portion(el, 1.0 - share),
                            t - super::portion(m.seconds(de), 1.0 - share),
                            index,
                        );
                    }
                }
                for (j, &out) in arcs.iter().enumerate() {
                    let arc = if backward { out } else { out ^ 1 };
                    if car && !self.active_car_ends.admits(g, arc) {
                        continue;
                    }
                    for &os in if m.sided() { choices(g, arc) } else { &[UNSIDED] } {
                        for state in states(arc, os) {
                            if let Some(via) = via {
                                if backward && via.next_state::<true>(de, arc) != state {
                                    continue;
                                }
                                if !backward && via.next_state::<true>(state, de) == super::NONE {
                                    continue;
                                }
                            }
                            let (d, l, t) = self.state.get(state);
                            if !d.is_finite() {
                                continue;
                            }
                            let turn = if let Some(ring) = &ring {
                                if backward {
                                    ring.turn(g, m, ArmMove::new(de, side, arc, os), own, j)
                                } else {
                                    ring.turn(g, m, ArmMove::new(arc, os, de, side), j, own)
                                }
                            } else if backward {
                                m.turn(de, arc)
                            } else {
                                m.turn(arc, de)
                            };
                            if !turn.is_finite() {
                                continue;
                            }
                            let c = if backward {
                                super::portion(w, share) + turn + d
                            } else {
                                d + turn + super::portion(w, share)
                            };
                            let turn_secs = if car {
                                if car_prefers_turns {
                                    if backward { m.car_turn_seconds(de, arc) } else { m.car_turn_seconds(arc, de) }
                                } else {
                                    turn
                                }
                            } else {
                                0.0
                            };
                            offer(
                                c,
                                l + super::portion(el, share),
                                t + turn_secs + super::portion(m.seconds(de), share),
                                data.labels.get(state).0,
                            );
                        }
                    }
                }
            }
        }
        best
    }

    /// Evaluate an endpoint against every compatible side. A query can be on
    /// the tree's seed stretch, so test both subtraction and junction arrival.
    pub(super) fn sided_point(&self, g: &Graph, m: &Metric, s: &Snap, backward: bool) -> Option<(f32, f32, f32)> {
        let mut best: Option<(f32, f32, f32)> = None;
        let el = g.edge_len(s.edge as usize);
        let mut offer = |c: f32, l: f32, t: f32| {
            if c.is_finite() && c >= 0.0 && best.is_none_or(|b| c < b.0) {
                best = Some((c, l.max(0.0), t.max(0.0)));
            }
        };
        for de in [s.edge * 2, s.edge * 2 + 1] {
            if !m.usable(de) {
                continue;
            }
            let before = if de & 1 == 0 { s.frac } else { 1.0 - s.frac };
            let share = if backward { 1.0 - before } else { before };
            let v = if backward { g.head(de) } else { g.tail(de) };
            let arcs = g.out_arcs(v);
            let ring = Ring::new(g, m, v);
            let own = arcs.iter().position(|&a| a == if backward { de ^ 1 } else { de }).unwrap();
            for side in snap_sides(g, s, s.original.unwrap_or(s.point), de) {
                let state = id(g, de, side);
                let w = m.weight(de) * factor(m, de, side);
                let (d, l, t) = self.state.get(state);
                offer(
                    d - super::portion(w, 1.0 - share),
                    l - super::portion(el, 1.0 - share),
                    t - super::portion(m.seconds(de), 1.0 - share),
                );
                for (j, &out) in arcs.iter().enumerate() {
                    let arc = if backward { out } else { out ^ 1 };
                    for &os in choices(g, arc) {
                        let (d, l, t) = self.state.get(id(g, arc, os));
                        if !d.is_finite() {
                            continue;
                        }
                        let turn = if backward {
                            ring.turn(g, m, ArmMove::new(de, side, arc, os), own, j)
                        } else {
                            ring.turn(g, m, ArmMove::new(arc, os, de, side), j, own)
                        };
                        let c = if backward {
                            super::portion(w, share) + turn + d
                        } else {
                            d + turn + super::portion(w, share)
                        };
                        offer(c, l + super::portion(el, share), t + super::portion(m.seconds(de), share));
                    }
                }
            }
        }
        best
    }
}

/// Price a joined physical line with continuous sides. Artificial loop/sketch
/// anchors can remove spurs; recomputing along the final line prevents a join
/// from hiding a crossing or changing sides halfway along a block.
pub(crate) fn along(g: &Graph, m: &Metric, des: &[u32], src: &Snap, dst: &Snap) -> Option<super::Found> {
    along_parts(g, m, des, src, dst, None)
}

/// Recover sides on connected matched runs. A reversal inside a stretch
/// keeps its physical side and prices only the portions actually travelled.
pub fn along_routes(g: &Graph, m: &Metric, routes: &[&crate::route::Route], src: &Snap, dst: &Snap) -> Option<super::Found> {
    let mut des = Vec::new();
    let mut portions = Vec::new();
    for route in routes {
        for (i, p) in route.pieces.iter().enumerate() {
            let virtual_turn = i == 0 && des.last().is_some_and(|&a| a ^ 1 == p.de) && !p.tail_real;
            des.push(p.de);
            portions.push((p.len / f64::from(g.edge_len((p.de >> 1) as usize)).max(1e-12), virtual_turn));
        }
    }
    if routes.len() == 1 {
        along(g, m, &des, src, dst)
    } else {
        along_parts(g, m, &des, src, dst, Some(&portions))
    }
}

fn along_parts(g: &Graph, m: &Metric, des: &[u32], src: &Snap, dst: &Snap, portions: Option<&[(f64, bool)]>) -> Option<super::Found> {
    if des.is_empty() {
        return None;
    }
    let mut previous = [INF; 2];
    let mut back = Vec::with_capacity(des.len());
    let first = des[0];
    let last = *des.last().unwrap();
    let starts = snap_sides(g, src, src.original.unwrap_or(src.point), first);
    let ends = snap_sides(g, dst, dst.original.unwrap_or(dst.point), last);
    for (i, &de) in des.iter().enumerate() {
        if !m.usable(de) {
            return None;
        }
        let mut costs = [INF; 2];
        let mut parents = [0u8; 2];
        let mut share = 1.0;
        if i == 0 {
            share -= if de & 1 == 0 { src.frac } else { 1.0 - src.frac };
        }
        if i + 1 == des.len() {
            share -= if de & 1 == 0 { 1.0 - dst.frac } else { dst.frac };
        }
        if share < 0.0 {
            return None;
        }
        let virtual_turn = portions.is_some_and(|p| p[i].1);
        if let Some(portions) = portions {
            share = portions[i].0;
        }
        let arcs = g.out_arcs(g.tail(de));
        let ring = (i > 0 && !virtual_turn).then(|| Ring::new(g, m, g.tail(de)));
        if i > 0 && g.head(des[i - 1]) != g.tail(de) {
            return None;
        }
        for (j, &side) in choices(g, de).iter().enumerate() {
            if (i == 0 && !starts.contains(&side)) || (i + 1 == des.len() && !ends.contains(&side)) {
                continue;
            }
            let w = super::portion(m.weight(de) * factor(m, de, side), share);
            if i == 0 {
                costs[j] = w;
                continue;
            }
            let incoming = des[i - 1];
            let a = arcs.iter().position(|&a| a == incoming ^ 1)?;
            let b = arcs.iter().position(|&a| a == de)?;
            for (k, &from) in choices(g, incoming).iter().enumerate() {
                let turn = if virtual_turn {
                    if from == UNSIDED || side == UNSIDED || side == from ^ 1 { 0.0 } else { INF }
                } else {
                    ring.as_ref().unwrap().turn(g, m, ArmMove::new(incoming, from, de, side), a, b)
                };
                let cost = previous[k] + turn + w;
                if cost < costs[j] {
                    costs[j] = cost;
                    parents[j] = k as u8;
                }
            }
        }
        previous = costs;
        back.push(parents);
    }
    let mut index = usize::from(previous[1] < previous[0]);
    let weight = previous[index];
    if !weight.is_finite() {
        return None;
    }
    let mut sides = vec![UNSIDED; des.len()];
    for i in (0..des.len()).rev() {
        sides[i] = choices(g, des[i])[index];
        index = back[i][index] as usize;
    }
    Some(super::Found {
        weight,
        des: des.to_vec(),
        sides,
        same_edge: des.len() == 1,
        settled: 0,
    })
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::{
        cost::Params,
        search::Search,
        test_support::{Network, at},
    };
    #[test]
    fn matched_midblock_reversal_prices_only_travelled_portions() {
        let mut n = Network::new(&[[0, 0], [100000, 0]]);
        n.edge(0, 1).way.level = kinds::BUSY;
        let g = n.build();
        let m = Metric::lazy(&g, Params::builtin("walk-chill", None).unwrap());
        let mut a = at(&g, 0, 0.25);
        a.original = Some([a.point[0], 0.0001]);
        let b = at(&g, 0, 0.75);
        let found = |de| super::super::Found {
            weight: 0.0,
            des: vec![de],
            sides: Vec::new(),
            same_edge: true,
            settled: 0,
        };
        let out = crate::route::assemble(&g, &m, &found(0), &a, &b);
        let back = crate::route::assemble(&g, &m, &found(1), &b, &a);
        let priced = along_routes(&g, &m, &[&out, &back], &a, &a).unwrap();
        assert_eq!(priced.sides, vec![LEFT, RIGHT]);
        assert!((priced.weight - m.weight(0)).abs() < 0.01);
        let mut south = a;
        south.original = Some([south.point[0], -0.0001]);
        assert!(
            along_routes(&g, &m, &[&out, &back], &a, &south).is_none(),
            "a midblock reversal cannot cross the road"
        );
    }

    #[test]
    fn reusable_workspace_keeps_bike_states_and_walking_defaults() {
        let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [10000, 10000]]);
        for (a, b) in [(0, 1), (1, 2), (1, 3)] {
            let edge = n.edge(a, b);
            edge.way.level = kinds::BUSY;
        }
        let g = n.build();
        let a = at(&g, 0, 0.3);
        let b = at(&g, 1, 0.7);
        let mut search = Search::new(&g);
        for name in [
            "safer",
            "direct",
            "explore",
            "scofflaw",
            "bike-blank",
            "walk-chill",
            "walk-direct",
            "walk-explore",
            "walk-blank",
        ] {
            let p = Params::builtin(name, None).unwrap();
            // Walks are sided by default; bikes aren't.
            let sidewinder_walk = name.starts_with("walk-");
            assert_eq!(p.sides, sidewinder_walk, "{name}");
            assert_eq!(p.absent_side_factor, if sidewinder_walk { 1.5 } else { 1.0 }, "{name}");
            let mut unsided = p;
            unsided.sides = false;
            let plain = Metric::cached(&g, unsided.clone());
            let expected = Search::new(&g).route(&g, &plain, &a, &b).unwrap();
            let mut changed = unsided;
            changed.sides = true;
            let m = Metric::cached(&g, changed);
            let found = search.route(&g, &m, &a, &b).unwrap();
            if !m.p.foot {
                assert_eq!(found.weight.to_bits(), expected.weight.to_bits());
                assert_eq!(found.des, expected.des);
                assert_eq!(found.settled, expected.settled);
                assert!(found.sides.is_empty());
            }
            let again = search.route(&g, &plain, &a, &b).unwrap();
            assert_eq!(again.weight.to_bits(), expected.weight.to_bits());
            assert_eq!(again.des, expected.des);
            assert_eq!(again.settled, expected.settled);
            assert!(again.sides.is_empty());
        }
        assert!(Params::builtin("walk-chill", Some(r#"{"absent_side_factor":0.5}"#)).is_err());
    }
}
