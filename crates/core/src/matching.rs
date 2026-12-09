//! Laying a line drawn on streets onto the graph: a saved route, a route
//! planned by another engine, a GPS track (`/v1/annotate`, #83).
//! Hidden-Markov map matching (Newson and Krumm, 2009), kept strict and
//! local:
//!
//! - every 10 m of the line, and every point it has, is matched to a stretch
//!   the model can use within 25 m;
//! - consecutive matches are joined along the streets by the shortest way,
//!   which may be at most half again the line's own length between them plus
//!   25 m, so a match never takes a shortcut the line didn't, nor goes round
//!   a block it didn't;
//! - a stretch of line with nothing within 25 m, or whose matches don't
//!   join up, is bridged when it's short (60 m of line) and the streets
//!   either side join up consistently; otherwise the line is left unmatched
//!   there, and matching starts again after it.
//!
//! How far to trust the line comes from the line: its points' distances
//! from their stretches give its spread (a saved route lies on its streets,
//! a GPS track wanders). On a line that lies on its streets, the match
//! follows it as it is, its turns and short there-and-back spurs too, and
//! the model's preferences only choose between ways a metre apart. On a
//! noisy line, turns cost (so it doesn't hop between a cycle track and the
//! road beside it), the model's preferences count for more, and each run
//! is then refined into the model's own route along the line, when that
//! follows the line in order (`refine`): what the rider most likely rode.
//! The same goes for a sparse line's corners cut between its points.
//!
//! Each matched run comes back as a `Route`, put together by
//! `route::assemble` like any searched route, so its facts (infrastructure,
//! crossings) are told by the same code as route answers. A line turning
//! back in the middle of a stretch is two runs, joined. Turn restrictions
//! and barriers play no part in matching: this says where a line went, not
//! where a route should go. A direction the model can't use (against a
//! one-way) can still be matched, at a price, as riders do go that way and
//! maps change.

use crate::cost::Metric;
use crate::geo::{haversine, interpolate, to_deg};
use crate::graph::{Graph, NONE};
use crate::route::{self, Route};
use crate::search::{Found, Search, SearchControl, SearchStopped, Snap};
use crate::snap::Snapper;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::Ordering as AtomicOrdering;

/// A point of the line matches a stretch within this many metres.
pub const RADIUS_M: f64 = 25.0;
/// The line is matched at points at most this far apart, besides its own.
const STEP_M: f64 = 10.0;
/// The nearest stretches a point can match, at most.
const MAX_CANDIDATES: usize = 16;
/// The spread of a point's distance from its stretch: 1.4826 times the
/// median distance from each point to its nearest stretch (Newson and
/// Krumm's estimate), times SIGMA_SCALE as the nearest stretch is often a
/// nearer one than the line's own where streets are dense, within these
/// bounds. A saved route lies on its stretches, to a metre or so, and gets
/// the floor; a GPS track gets more.
const SIGMA_SCALE: f64 = 2.0;
const SIGMA_MIN_M: f64 = 2.0;
const SIGMA_MAX_M: f64 = 10.0;
/// Turns cost their most from this spread (`U_TURN`).
const SIGMA_NOISY_M: f64 = 6.0;
/// A line is matched again when its points lie this much further from their
/// matches than its first spread says.
const SIGMA_AGAIN: f64 = 1.25;
/// The line's first and last points have this much of the spread.
const END_SHARPEN: f64 = 0.5;
/// Only the line's own points are observations: between them, it may cut a
/// corner its streets go round (a track thinned to a point every 50 m). A
/// point this many metres along the line from the nearest of its own has a
/// spread of at least CHORD_SPREAD times that, as a corner cut at 90°
/// strays by about 0.7 times it.
const CHORD_SPREAD: f64 = 0.35;
/// ...unless it lies within ON_STREET_M of a stretch running within
/// ON_STREET_DEG of its way: a saved route's long straight runs are on
/// their street all along.
const ON_STREET_M: f64 = 1.5;
const ON_STREET_DEG: f64 = 15.0;
/// A metre's difference between the way along the streets and the line's
/// own length, between two matches, costs 1 / BETA_M.
const BETA_M: f64 = 4.0;
/// The way along the streets between consecutive matches is at most
/// ROUTE_STRETCH times the line between them, plus ROUTE_SLACK_M.
const ROUTE_STRETCH: f64 = 1.5;
const ROUTE_SLACK_M: f64 = 25.0;
/// Refining a run (`refine`): straying from the line costs a stretch's
/// weight times the mean of (its distance from the line / the spread there)²
/// times this, from CORRIDOR_STRAY_EXACT on a line that lies on its streets,
/// falling quickly (the cube of 1 - noise) to CORRIDOR_STRAY_NOISY on a line
/// as noisy as SIGMA_NOISY_M; the route
/// may be at most CORRIDOR_LONGER times the line, plus ROUTE_SLACK_M.
const CORRIDOR_STRAY_EXACT: f64 = 2.0;
const CORRIDOR_STRAY_NOISY: f64 = 0.1;
const CORRIDOR_LONGER: f64 = 1.25;
/// A line that lies on its streets is refined only where it cuts corners:
/// at CUT_MIN of a run's points or more, and one in CUT_SHARE.
const CUT_MIN: usize = 3;
const CUT_SHARE: usize = 20;
/// A metre against a direction the model can't use costs this.
const WRONG_WAY_PER_M: f64 = 0.2;
/// A metre the model would rather avoid costs this times its excess (its
/// cost per metre over the model's least, less one): where the line could
/// be on either of two ways, as when a track thinned to a point every 50 m
/// cuts a corner a cycle track goes round, the one its route would take.
/// A line planned by the same model agrees with it anyway. The excess
/// counts up to EXCESS_MAX: a tie-breaker, not a reason to leave the line
/// (a route that starts a few metres along a busy road).
const MODEL_PRIOR: f64 = 0.02;
/// On a noisy line, where it can't say which of two ways beside each other
/// it was on, the model says more: up to this many times more.
const PRIOR_NOISY: f64 = 9.0;
/// Where the line is sure of its street, the model still counts this much:
/// enough to choose between two ways a metre apart (a cycle track drawn
/// beside its road), not to leave the line for one a few metres off.
const DOUBT_MIN: f64 = 0.25;
const EXCESS_MAX: f64 = 10.0;
/// Turning back costs U_TURN, and each right angle turned at a junction
/// between matches TURN_PER_RIGHT_ANGLE (bends under TURN_MIN_DEG are free),
/// on a line as noisy as SIGMA_NOISY_M; in proportion between SIGMA_MIN_M
/// and that, down to U_TURN_MIN and nothing on a line that lies on its
/// streets. A noisy line mustn't hop between a cycle track and the road
/// beside it (every hop is two turns), while a saved route's own turns, and
/// the short there-and-back spurs a walk can make to change sides, are
/// followed as they are.
const U_TURN: f64 = 5.0;
const U_TURN_MIN: f64 = 2.0;
const TURN_PER_RIGHT_ANGLE: f64 = 2.0;
const TURN_MIN_DEG: f64 = 20.0;
/// A match up to this far behind the last on the same stretch is noise: the
/// line stays where it was.
const BACK_M: f64 = 15.0;
/// A line turning back this close to a junction turns there.
const REVERSE_MIN_M: f64 = 3.0;
/// Turning back in the middle of a stretch costs this much more on a line as
/// noisy as SIGMA_NOISY_M: a GPS track wanders back and forth, riders seldom do.
const REVERSE_NOISY: f64 = 20.0;
/// The longest stretch of line bridged without a match.
pub const MAX_GAP_M: f64 = 60.0;
/// A matched run shorter than this, and not the whole line, isn't a
/// confident match.
const MIN_RUN_M: f64 = 20.0;
/// States this much costlier than their point's best are dropped.
const BEAM: f64 = 60.0;
/// Trees of the streets around a junction are worked out at least this far.
const TREE_MIN_M: f64 = 40.0;
/// Trees kept for reuse, at most, before they're all dropped.
const TREES_KEPT: usize = 4096;

/// A matched run of the line.
pub struct Run {
    pub route: Route,
    /// For each matched point: its distance along `route.coords`, and its
    /// position on the input line (segment index plus fraction). Both never
    /// decrease.
    pub table: Vec<(f64, f64)>,
    /// Where the run starts and ends on the input line, as positions...
    pub from: f64,
    pub to: f64,
    /// ...and as metres along it.
    pub from_m: f64,
    pub to_m: f64,
    /// It goes on from the run before it, with no gap: the line turned back
    /// in the middle of a stretch between them.
    pub joined: bool,
    /// Where its route starts and ends, on their stretches.
    pub start: Snap,
    pub end: Snap,
}

pub struct Matched {
    pub runs: Vec<Run>,
    /// The input line's length, metres.
    pub length: f64,
    /// Junctions settled by the searches between matches (the work done).
    pub settled: usize,
    /// The spread of the line's distances from its stretches, metres (SIGMA_MIN_M to SIGMA_MAX_M).
    pub sigma: f64,
    /// Runs whose route the model refined (a noisy line's).
    pub refined: usize,
}

/// A point to match: on the input line at `at` (segment index plus
/// fraction), `along` metres from its start.
struct Column {
    point: [f64; 2],
    at: f64,
    /// The last input point this one stands for: the same as `at` but where
    /// the input repeats the point.
    upto: f64,
    along: f64,
    /// One of the line's own points, not one between them.
    vertex: bool,
    /// How unsure the line is here, 0 (on its street) to 1: how much the
    /// model's preferences count in moving to it.
    doubt: f64,
    /// The spread of its distances from its stretches, this pass.
    sigma: f64,
    states: Vec<State>,
}

impl Column {
    /// What matching state `i` costs here.
    fn emit(&self, i: usize) -> f64 {
        0.5 * (f64::from(self.states[i].dist) / self.sigma).powi(2)
    }

    /// State `i`'s point, as snapping would give it.
    fn snap(&self, g: &Graph, i: usize) -> Snap {
        let s = &self.states[i];
        Snap {
            original: Some(self.point),
            ..crate::snap::snap_at(g, s.de >> 1, s.seg, s.t, f64::from(s.dist))
        }
    }
}

/// A direction of a stretch near a point, and where on it: kept small, as a
/// long line has hundreds of thousands (its snap is worked out when chosen).
struct State {
    de: u32,
    /// The segment of the stretch's line nearest the point, and how far along it.
    seg: u32,
    t: f64,
    /// Metres along the direction, from its start.
    pos: f64,
    /// Its excess under the model (`Ways::excess`).
    excess: f64,
    /// Metres from the point.
    dist: f32,
    /// The model can't use this direction.
    wrong: bool,
}

/// Junctions' ids hashed with one multiply: no SipHash for keys a request makes.
#[derive(Default)]
pub(crate) struct NodeHasher(u64);
impl Hasher for NodeHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, x: u32) {
        self.0 = u64::from(x).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}
pub(crate) type Nodes<V> = HashMap<u32, V, BuildHasherDefault<NodeHasher>>;

/// The best way found to a junction: its cost, length, wrong-way metres,
/// and its first and last directions (NONE at the source).
#[derive(Clone, Copy)]
struct Label {
    cost: f64,
    dist: f64,
    wrong: f64,
    /// Metres times their excess under the model (`Ways::excess`).
    prior: f64,
    first: u32,
    last: u32,
}

struct Tree {
    bound: f64,
    nodes: Nodes<Label>,
}

#[derive(PartialEq)]
struct Item(f64, u32);
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.total_cmp(&self.0).then(o.1.cmp(&self.1))
    }
}

/// The ways along the streets between matches, worked out per junction and kept.
struct Ways<'a> {
    g: &'a Graph,
    m: &'a Metric<'a>,
    control: &'a SearchControl,
    trees: Nodes<Tree>,
    settled: usize,
    /// How noisy the line is, 0 (on its streets) to 1 (SIGMA_NOISY_M): what
    /// turns cost.
    noise: f64,
    /// What a metre costs per unit of excess (`MODEL_PRIOR`, more on a noisy line).
    prior: f64,
}

/// How a match moves on from the last.
#[derive(Clone, Copy, PartialEq)]
enum Move {
    /// Along the same direction (or staying put).
    Along,
    /// Through junctions.
    Via,
    /// Turning back in the middle of the stretch.
    Reverse,
}

impl<'a> Ways<'a> {
    fn len(&self, de: u32) -> f64 {
        f64::from(self.g.edge_len[(de >> 1) as usize])
    }

    /// How much worse than the model's best a metre of this direction is
    /// (its cost per metre over the least, less one), against it priced as
    /// the other way: what the model would rather avoid.
    fn excess(&self, de: u32) -> f64 {
        let len = self.len(de);
        let w = if self.m.usable(de) { self.m.weight(de) } else { self.m.weight(de ^ 1) };
        if len > 0.0 && w.is_finite() && self.m.min_per_m > 0.0 {
            (f64::from(w) / (len * f64::from(self.m.min_per_m)) - 1.0).clamp(0.0, EXCESS_MAX)
        } else {
            0.0
        }
    }

    /// Whether a direction can be matched, and whether it's against the model.
    fn wrong(&self, de: u32) -> Option<bool> {
        if self.m.usable(de) {
            Some(false)
        } else if self.m.usable(de ^ 1) {
            Some(true)
        } else {
            None
        }
    }

    fn tree(&mut self, v: u32, bound: f64) -> Result<&Tree, SearchStopped> {
        if self.trees.get(&v).is_none_or(|t| t.bound < bound) {
            if self.trees.len() >= TREES_KEPT {
                self.trees.clear();
            }
            let bound = bound.max(TREE_MIN_M);
            let tree = self.grow(v, bound)?;
            self.trees.insert(v, tree);
        }
        Ok(&self.trees[&v])
    }

    /// Dijkstra from a junction, by length, with a wrong-way metre and a
    /// metre the model would rather avoid counting as the extra they cost
    /// (so the way chosen between two matches is the cheapest move), as far
    /// as `bound`.
    fn grow(&mut self, v: u32, bound: f64) -> Result<Tree, SearchStopped> {
        let g = self.g;
        let mut nodes: Nodes<Label> = Nodes::default();
        let mut heap = BinaryHeap::new();
        nodes.insert(
            v,
            Label {
                cost: 0.0,
                dist: 0.0,
                wrong: 0.0,
                prior: 0.0,
                first: NONE,
                last: NONE,
            },
        );
        heap.push(Item(0.0, v));
        while let Some(Item(cost, u)) = heap.pop() {
            let here = nodes[&u];
            if cost > here.cost {
                continue;
            }
            if let Some(reason) = self.control.settle(self.settled) {
                return Err(reason);
            }
            self.settled += 1;
            if self.control.cancelled.load(AtomicOrdering::Relaxed) {
                return Err(SearchStopped::Cancelled);
            }
            if self.settled >= self.control.max_settled {
                return Err(SearchStopped::Exhausted);
            }
            for &de in g.out_arcs(u) {
                let Some(wrong) = self.wrong(de) else {
                    continue;
                };
                let len = f64::from(g.edge_len[(de >> 1) as usize]);
                let excess = self.excess(de);
                let c = cost + len * (1.0 + if wrong { WRONG_WAY_PER_M * BETA_M } else { 0.0 } + MODEL_PRIOR * BETA_M * excess);
                if c > bound {
                    continue;
                }
                let w = g.head(de);
                if nodes.get(&w).is_none_or(|l| c < l.cost) {
                    nodes.insert(
                        w,
                        Label {
                            cost: c,
                            dist: here.dist + len,
                            wrong: here.wrong + if wrong { len } else { 0.0 },
                            prior: here.prior + len * excess,
                            first: if here.first == NONE { de } else { here.first },
                            last: de,
                        },
                    );
                    heap.push(Item(c, w));
                }
            }
        }
        Ok(Tree { bound, nodes })
    }

    /// The directions from junction `a` to junction `b`, in order.
    fn path(&mut self, a: u32, b: u32, bound: f64) -> Result<Vec<u32>, SearchStopped> {
        let g = self.g;
        let tree = self.tree(a, bound)?;
        let mut out = Vec::new();
        let mut at = b;
        while at != a {
            let Some(l) = tree.nodes.get(&at) else {
                break;
            };
            if l.last == NONE {
                break;
            }
            out.push(l.last);
            at = g.tail(l.last);
        }
        out.reverse();
        Ok(out)
    }

    /// The cost of moving from one match to the next, `line_m` metres on
    /// along the line, and how; None when it can't be done within the
    /// limits, or for less than `cap`.
    fn step(&mut self, s: &State, t: &State, line_m: f64, cap: f64, doubt: f64) -> Result<Option<(f64, Move)>, SearchStopped> {
        let weight = self.prior * (DOUBT_MIN + (1.0 - DOUBT_MIN) * doubt);
        let most = ROUTE_STRETCH * line_m + ROUTE_SLACK_M;
        let mut best: Option<(f64, Move)> = None;
        let mut cap = cap;
        if s.de == t.de && t.pos >= s.pos - BACK_M {
            let d = (t.pos - s.pos).max(0.0);
            let c = (d - line_m).abs() / BETA_M + if s.wrong { d * WRONG_WAY_PER_M } else { 0.0 } + d * s.excess * weight;
            if c < cap {
                best = Some((c, Move::Along));
                cap = c;
            }
        }
        let u_turn = U_TURN_MIN + (U_TURN - U_TURN_MIN) * self.noise;
        let rest = (self.len(s.de) - s.pos).max(0.0);
        let bound = most - rest - t.pos;
        // A way through junctions is at least rest + t.pos long.
        if bound >= 0.0 && (rest + t.pos - line_m).max(0.0) / BETA_M < cap {
            let (g, noise) = (self.g, self.noise);
            let (a, b) = (g.head(s.de), g.tail(t.de));
            let tree = self.tree(a, bound)?;
            if let Some(&l) = tree.nodes.get(&b)
                && l.cost <= bound
            {
                let d = rest + l.dist + t.pos;
                let wrong = if s.wrong { rest } else { 0.0 } + l.wrong + if t.wrong { t.pos } else { 0.0 };
                let prior = rest * s.excess + l.prior + t.pos * t.excess;
                let mut c = (d - line_m).abs() / BETA_M + wrong * WRONG_WAY_PER_M + prior * weight;
                let back = (l.last == NONE && t.de == s.de ^ 1) || (l.first != NONE && l.first == s.de ^ 1) || (l.last != NONE && l.last == t.de ^ 1);
                if back {
                    c += u_turn;
                }
                if noise > 0.0 && c < cap {
                    // The turns on the way: back from the next match to this one.
                    let mut turned = 0.0;
                    let (mut next, mut at) = (t.de, b);
                    while let Some(arc) = tree.nodes.get(&at).map(|l| l.last).filter(|&arc| arc != NONE) {
                        turned += turn(g, arc, next);
                        (next, at) = (arc, g.tail(arc));
                    }
                    turned += turn(g, s.de, next);
                    c += turned * TURN_PER_RIGHT_ANGLE * noise;
                }
                if c < cap {
                    best = Some((c, Move::Via));
                    cap = c;
                }
            }
        }
        // Turning back where it is, in the middle of the stretch, only when
        // that fits better than at a junction: it ends the route there.
        if t.de == s.de ^ 1 && rest > REVERSE_MIN_M {
            // Where s is, along t's direction.
            let back = self.len(s.de) - s.pos;
            if t.pos >= back - BACK_M {
                let d = (t.pos - back).max(0.0);
                let c =
                    (d - line_m).abs() / BETA_M + if t.wrong { d * WRONG_WAY_PER_M } else { 0.0 } + d * t.excess * weight + u_turn + REVERSE_NOISY * self.noise;
                if c < cap {
                    best = Some((c, Move::Reverse));
                }
            }
        }
        Ok(best)
    }

    fn bound(&self, s: &State, t: &State, line_m: f64) -> f64 {
        ROUTE_STRETCH * line_m + ROUTE_SLACK_M - (self.len(s.de) - s.pos).max(0.0) - t.pos
    }
}

/// Matches `line` (at least two points) onto the graph, under the model's
/// access (`m`). Work counts against `control`'s limit, like a search.
pub fn match_line(
    g: &Graph,
    m: &Metric,
    snapper: &Snapper,
    line: &[[f64; 2]],
    control: &SearchControl,
    search: Option<&mut Search>,
) -> Result<Matched, SearchStopped> {
    let length: f64 = line.windows(2).map(|w| haversine(w[0], w[1])).sum();
    let points = sample(line);
    let mut ways = Ways {
        g,
        m,
        control,
        trees: Nodes::default(),
        settled: 0,
        noise: 0.0,
        prior: MODEL_PRIOR,
    };
    let mut cols: Vec<Column> = Vec::with_capacity(points.len());
    let mut nearest = Vec::new();
    let mut spread = Vec::with_capacity(points.len());
    for (k, x) in points.iter().enumerate() {
        if k % 256 == 0 && control.cancelled.load(AtomicOrdering::Relaxed) {
            return Err(SearchStopped::Cancelled);
        }
        let mut near = snapper.near(g, m, x.point, RADIUS_M);
        near.truncate(MAX_CANDIDATES);
        if let Some(s) = near.first()
            && x.from_vertex == 0.0
        {
            nearest.push(f64::from(s.dist_m));
        }
        // A point between the line's own that lies on a stretch running its
        // way is on its street: the line doesn't cut a corner there.
        let on_street = near.iter().take_while(|s| f64::from(s.dist_m) <= ON_STREET_M).any(|s| {
            let pts = g.edge_points(s.edge as usize);
            let i = (s.seg as usize).min(pts.len().saturating_sub(2));
            let along = crate::geo::bearing([to_deg(pts[i][0]), to_deg(pts[i][1])], [to_deg(pts[i + 1][0]), to_deg(pts[i + 1][1])]);
            let d = f64::from(crate::cost::angle_delta(x.bearing, along).abs());
            d.min(180.0 - d) <= ON_STREET_DEG
        });
        spread.push(if on_street { 0.0 } else { CHORD_SPREAD * x.from_vertex });
        cols.push(Column {
            point: x.point,
            at: x.at,
            upto: x.upto,
            along: x.along,
            vertex: x.from_vertex == 0.0,
            doubt: 0.0,
            sigma: SIGMA_MIN_M,
            states: near
                .into_iter()
                .flat_map(|s| [s.edge * 2, s.edge * 2 + 1].map(|de| (de, s)))
                .filter_map(|(de, s)| {
                    let wrong = if m.usable(de) {
                        false
                    } else if m.usable(de ^ 1) {
                        true
                    } else {
                        return None;
                    };
                    let len = f64::from(g.edge_len[s.edge as usize]);
                    let pos = if de & 1 == 0 { s.frac * len } else { (1.0 - s.frac) * len };
                    Some(State {
                        de,
                        seg: s.seg,
                        t: s.t,
                        pos,
                        excess: ways.excess(de),
                        dist: s.dist_m,
                        wrong,
                    })
                })
                .collect(),
        });
    }
    let mut sigma = (SIGMA_SCALE * 1.4826 * median(&mut nearest)).clamp(SIGMA_MIN_M, SIGMA_MAX_M);
    let (mut runs, mut residuals) = pass(&mut ways, &mut cols, &spread, sigma, length)?;
    // Where streets are dense, a noisy line's nearest stretches are often
    // nearer than its own: the distances from its points to their matches
    // say how noisy it is. Match again if it's noisier than first thought
    // (the trees between matches are kept, so this costs little).
    let again = (1.4826 * median(&mut residuals)).clamp(SIGMA_MIN_M, SIGMA_MAX_M);
    if again > SIGMA_AGAIN * sigma {
        sigma = again;
        (runs, _) = pass(&mut ways, &mut cols, &spread, sigma, length)?;
    }
    let mut refined = 0;
    // A noisy line can't say which of the ways beside each other it took (a
    // cycle track, the road, its sidewalk), nor a sparse one which way it
    // went round a corner it cuts: within such a run, the model's own route
    // along the line says, when it follows the line in order. A line that
    // lies on its streets keeps its match.
    if let Some(search) = search {
        // Each matched point's spread: where the line can stray from its streets.
        let spreads: Vec<(f64, f64)> = cols.iter().zip(&spread).map(|(c, &s)| (c.along, sigma.max(s))).collect();
        for run in &mut runs {
            let (a, b) = (spreads.partition_point(|x| x.0 < run.from_m), spreads.partition_point(|x| x.0 <= run.to_m));
            let cut = spreads[a..b].iter().filter(|x| x.1 > sigma).count();
            let unsure = ways.noise > 0.0 || (cut >= CUT_MIN && cut * CUT_SHARE >= b - a);
            if unsure && let Some(better) = refine(&mut ways, search, line, run, &spreads[a..b])? {
                *run = better;
                refined += 1;
            }
        }
    }
    Ok(Matched {
        runs,
        length,
        settled: ways.settled,
        sigma,
        refined,
    })
}

/// A run's route again, as the model's cheapest route between its ends on
/// stretches that lie along the run's piece of line (every 10 m within
/// RADIUS_M of it, but the first and last), straying from it at a cost
/// that falls as the line's spread there grows (`spreads`: metres along the
/// line, and the spread, for each of the run's matched points). None when
/// there's no such route, or it doesn't follow the line in order, or is
/// much longer than it.
fn refine(ways: &mut Ways, search: &mut Search, line: &[[f64; 2]], run: &Run, spreads: &[(f64, f64)]) -> Result<Option<Run>, SearchStopped> {
    if spreads.is_empty() {
        return Ok(None);
    }
    let (g, m) = (ways.g, ways.m);
    let last = line.len() - 1;
    let (a, b) = ((run.from.floor() as usize).min(last), (run.to.ceil() as usize).min(last));
    if b <= a {
        return Ok(None);
    }
    // The run's piece of line, from where it starts to where it ends.
    let at = |x: f64| {
        let i = (x.floor() as usize).min(last.saturating_sub(1));
        interpolate(line[i], line[i + 1], (x - i as f64).clamp(0.0, 1.0))
    };
    let mut piece = vec![at(run.from)];
    piece.extend((a..=b).filter(|&i| (i as f64) > run.from && (i as f64) < run.to).map(|i| line[i]));
    piece.push(at(run.to));
    piece.dedup();
    if piece.len() < 2 {
        return Ok(None);
    }
    let along: f64 = piece.windows(2).map(|w| haversine(w[0], w[1])).sum();
    let near = Near::new(&piece);
    let (src, dst) = (run.start, run.end);
    let (start, end) = (src.edge, dst.edge);
    // Straying costs most on a line that lies on its streets.
    let stray = CORRIDOR_STRAY_NOISY + (CORRIDOR_STRAY_EXACT - CORRIDOR_STRAY_NOISY) * (1.0 - ways.noise).powi(3);
    let spread_at = |m: f64| {
        let i = spreads.partition_point(|x| x.0 < run.from_m + m).min(spreads.len() - 1);
        let j = i.saturating_sub(1);
        // The nearer of the matched points either side.
        if (spreads[j].0 - (run.from_m + m)).abs() < (spreads[i].0 - (run.from_m + m)).abs() {
            spreads[j].1
        } else {
            spreads[i].1
        }
    };
    let costs = std::cell::RefCell::new(Nodes::<f32>::default());
    let extra = |de: u32| {
        let e = de >> 1;
        if let Some(&c) = costs.borrow().get(&e) {
            return c;
        }
        let pts = g.de_points(e * 2);
        let (mut worst, mut sum, mut n) = (0.0f64, 0.0, 0.0);
        for w in pts.windows(2) {
            let k = (haversine(w[0], w[1]) / STEP_M).ceil().max(1.0) as usize;
            for i in 0..=k {
                let (d, at) = near.distance(interpolate(w[0], w[1], i as f64 / k as f64));
                worst = worst.max(d);
                sum += (d.min(2.0 * RADIUS_M) / spread_at(at)).powi(2);
                n += 1.0;
            }
        }
        let c = if worst > RADIUS_M && e != start && e != end {
            f32::INFINITY
        } else {
            let w = m.weight(e * 2).min(m.weight(e * 2 + 1));
            (f64::from(w) * stray * sum / n) as f32
        };
        costs.borrow_mut().insert(e, c);
        c
    };
    let control = search.control.clone();
    search.control = SearchControl {
        max_settled: ways.control.max_settled.saturating_sub(ways.settled),
        ..ways.control.clone()
    };
    let found = search.route_corridor(g, m, &src, &dst, extra);
    ways.settled += search.settled;
    let stopped = search.stopped;
    search.control = control;
    if let Some(reason) = stopped {
        return Err(reason);
    }
    let Some(found) = found else {
        return Ok(None);
    };
    // The same way as matched: the match, and where its points lie, stand.
    if found.des.iter().eq(run.route.pieces.iter().map(|p| &p.de)) {
        return Ok(None);
    }
    let route = route::assemble(g, m, &found, &src, &dst);
    if route.distance > CORRIDOR_LONGER * along + ROUTE_SLACK_M || !crate::sketch::ordered_controlled(&piece, &route.coords, RADIUS_M + STEP_M, ways.control)? {
        return Ok(None);
    }
    // Where each of its points lies on the input line, in order.
    let mut table = Vec::with_capacity(route.coords.len());
    let (mut d, mut seg, mut previous) = (0.0, a, run.from);
    for (i, &p) in route.coords.iter().enumerate() {
        if i > 0 {
            d += haversine(route.coords[i - 1], p);
        }
        let (mut best, mut best_at) = (f64::INFINITY, previous);
        let mut ahead = 0.0;
        for j in seg..b {
            let (x, f) = project(line[j], line[j + 1], p);
            let pos = (j as f64 + f).clamp(previous, run.to);
            if x < best && pos >= previous {
                (best, best_at) = (x, pos);
            }
            ahead += haversine(line[j], line[j + 1]);
            if ahead > 2.0 * MAX_GAP_M && best <= RADIUS_M + STEP_M {
                break;
            }
        }
        previous = best_at;
        seg = (best_at.floor() as usize).max(a).min(b.saturating_sub(1));
        table.push((d, best_at));
    }
    Ok(Some(Run { route, table, ..*run }))
}

/// The nearest point of a segment to `p`: metres away, and how far along.
fn project(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> (f64, f64) {
    let kx = a[1].to_radians().cos() * 111_320.0;
    let (bx, by) = (crate::geo::longitude_delta(a[0], b[0]) * kx, (b[1] - a[1]) * 110_540.0);
    let (px, py) = (crate::geo::longitude_delta(a[0], p[0]) * kx, (p[1] - a[1]) * 110_540.0);
    let l2 = bx * bx + by * by;
    let f = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
    ((px - f * bx).hypot(py - f * by), f)
}

/// Distances to a piece of line, by a grid over its segments.
struct Near<'a> {
    line: &'a [[f64; 2]],
    /// Metres along the line to each of its points.
    cum: Vec<f64>,
    cells: HashMap<(i64, i64), Vec<usize>>,
    origin: [f64; 2],
    kx: f64,
}

impl<'a> Near<'a> {
    const CELL_M: f64 = 50.0;

    fn new(line: &'a [[f64; 2]]) -> Self {
        let origin = line[0];
        let kx = origin[1].to_radians().cos() * 111_320.0;
        let mut cum = vec![0.0];
        for w in line.windows(2) {
            cum.push(cum.last().unwrap() + haversine(w[0], w[1]));
        }
        let mut near = Near {
            line,
            cum,
            cells: HashMap::new(),
            origin,
            kx,
        };
        // Each segment goes in the cells around points along it at most half
        // a cell apart: a point within 2 * RADIUS_M of it is in one of them,
        // and a long diagonal costs cells in proportion to its length, not
        // its box.
        let cell = |v: f64| (v / Self::CELL_M).floor() as i64;
        for i in 0..line.len() - 1 {
            let (a, b) = (near.xy(line[i]), near.xy(line[i + 1]));
            let n = ((b[0] - a[0]).hypot(b[1] - a[1]) / (Self::CELL_M / 2.0)).ceil().max(1.0) as usize;
            for k in 0..=n {
                let f = k as f64 / n as f64;
                let (x, y) = (cell(a[0] + (b[0] - a[0]) * f), cell(a[1] + (b[1] - a[1]) * f));
                for cx in x - 2..=x + 2 {
                    for cy in y - 2..=y + 2 {
                        let segs = near.cells.entry((cx, cy)).or_default();
                        if segs.last() != Some(&i) {
                            segs.push(i);
                        }
                    }
                }
            }
        }
        near
    }

    fn xy(&self, p: [f64; 2]) -> [f64; 2] {
        [crate::geo::longitude_delta(self.origin[0], p[0]) * self.kx, (p[1] - self.origin[1]) * 110_540.0]
    }

    /// Metres from `p` to the line (infinity beyond RADIUS_M or so), and
    /// metres along the line to its nearest point.
    fn distance(&self, p: [f64; 2]) -> (f64, f64) {
        let q = self.xy(p);
        let key = ((q[0] / Self::CELL_M).floor() as i64, (q[1] / Self::CELL_M).floor() as i64);
        self.cells.get(&key).map_or((f64::INFINITY, 0.0), |segs| {
            segs.iter()
                .map(|&i| {
                    let (d, f) = project(self.line[i], self.line[i + 1], p);
                    (d, self.cum[i] + f * (self.cum[i + 1] - self.cum[i]))
                })
                .fold((f64::INFINITY, 0.0), |a, b| if b.0 < a.0 { b } else { a })
        })
    }
}

/// The middle value, or 0 for none.
fn median(xs: &mut [f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    xs.sort_unstable_by(f64::total_cmp);
    xs[xs.len() / 2]
}

/// One Viterbi pass over the points with this spread: the runs, and the
/// distances from the line's own points to their matches.
fn pass(ways: &mut Ways, cols: &mut [Column], spread: &[f64], sigma: f64, length: f64) -> Result<(Vec<Run>, Vec<f64>), SearchStopped> {
    let control = ways.control;
    let last = cols.len().saturating_sub(1);
    let doubt = |sigma: f64| ((sigma - SIGMA_MIN_M) / (SIGMA_NOISY_M - SIGMA_MIN_M)).clamp(0.0, 1.0);
    for (i, (c, &spread)) in cols.iter_mut().zip(spread).enumerate() {
        // A route's ends are where it was snapped: on the stretch it starts
        // or ends on, which may be a metre or two past a junction.
        let sigma = if i == 0 || i == last { sigma * END_SHARPEN } else { sigma.max(spread) };
        c.doubt = doubt(sigma);
        c.sigma = sigma;
    }
    ways.noise = doubt(sigma);
    ways.prior = MODEL_PRIOR * (1.0 + PRIOR_NOISY * ways.noise);
    let cols = &*cols;
    let mut residuals = Vec::new();
    let mut runs = Vec::new();
    let mut j = 0;
    while j < cols.len() {
        if cols[j].states.is_empty() {
            j += 1;
            continue;
        }
        // One layer per matched point: (column, per state: cost, best previous state).
        let mut layers: Vec<(usize, Vec<(f64, u32)>)> = vec![(j, (0..cols[j].states.len()).map(|i| (cols[j].emit(i), NONE)).collect())];
        for k in j + 1..cols.len() {
            if control.cancelled.load(AtomicOrdering::Relaxed) {
                return Err(SearchStopped::Cancelled);
            }
            let (a, prev) = layers.last().unwrap();
            let a = *a;
            let line_m = cols[k].along - cols[a].along;
            if k > a + 1 && line_m > MAX_GAP_M {
                break;
            }
            let mut next = vec![(f64::INFINITY, NONE); cols[k].states.len()];
            for (ti, t) in cols[k].states.iter().enumerate() {
                for (si, s) in cols[a].states.iter().enumerate() {
                    let before = prev[si].0;
                    if !before.is_finite() {
                        continue;
                    }
                    if let Some((c, _)) = ways.step(s, t, line_m, next[ti].0 - before, cols[k].doubt)?
                        && before + c < next[ti].0
                    {
                        next[ti] = (before + c, si as u32);
                    }
                }
                next[ti].0 += cols[k].emit(ti);
            }
            let best = next.iter().map(|x| x.0).fold(f64::INFINITY, f64::min);
            if best.is_finite() {
                for x in &mut next {
                    if x.0 > best + BEAM {
                        x.0 = f64::INFINITY;
                    }
                }
                layers.push((k, next));
            }
        }
        let last = layers.last().unwrap().0;
        runs.extend(chain(ways, cols, &layers, length, &mut residuals)?);
        j = last + 1;
    }
    Ok((runs, residuals))
}

/// The turn from one direction onto the next, in right angles (0 for a bend
/// under TURN_MIN_DEG).
fn turn(g: &Graph, from: u32, onto: u32) -> f64 {
    let d = f64::from(crate::cost::angle_delta(g.bearing_in(from), g.bearing_out(onto)).abs());
    if d < TURN_MIN_DEG { 0.0 } else { d / 90.0 }
}

/// A point to match.
struct Sample {
    point: [f64; 2],
    /// Its position on the line, and the last input point it stands for
    /// (later where the input repeats the point).
    at: f64,
    upto: f64,
    /// Metres along the line.
    along: f64,
    /// Metres along the line to the nearest of its own points.
    from_vertex: f64,
    /// The way its piece of line runs, degrees (between the line's own points).
    bearing: f64,
}

/// The points to match: the line's own, and points between them at most
/// STEP_M apart.
fn sample(line: &[[f64; 2]]) -> Vec<Sample> {
    let mut out: Vec<Sample> = Vec::new();
    let mut along = 0.0;
    for (i, &p) in line.iter().enumerate() {
        if i > 0 {
            let len = haversine(line[i - 1], p);
            if len <= 0.0 {
                if let Some(last) = out.last_mut() {
                    last.upto = i as f64;
                }
                continue;
            }
            let n = (len / STEP_M).ceil() as usize;
            for k in 1..n {
                let f = k as f64 / n as f64;
                let at = (i - 1) as f64 + f;
                out.push(Sample {
                    point: interpolate(line[i - 1], p, f),
                    at,
                    upto: at,
                    along: along + len * f,
                    from_vertex: len * f.min(1.0 - f),
                    bearing: crate::geo::bearing(line[i - 1], p),
                });
            }
            along += len;
        }
        out.push(Sample {
            point: p,
            at: i as f64,
            upto: i as f64,
            along,
            from_vertex: 0.0,
            bearing: 0.0,
        });
    }
    out
}

/// A route being put together from matched points.
struct Part {
    des: Vec<u32>,
    start: Snap,
    /// Where the start is along the first direction, metres.
    start_pos: f64,
    /// The matched point (column, state) it ends at, so far.
    end: (usize, usize),
    /// Each matched point: its column, its piece, and metres along that
    /// piece's direction (never going back on a piece).
    at: Vec<(usize, usize, f64)>,
}

impl Part {
    fn new(col: usize, de: u32, pos: f64, start: Snap, end: (usize, usize)) -> Part {
        Part {
            des: vec![de],
            start,
            start_pos: pos,
            end,
            at: vec![(col, 0, pos)],
        }
    }

    /// On along the same piece to state `to`, or staying put where the
    /// match fell back.
    fn along(&mut self, pos: f64, to: (usize, usize)) {
        let &(_, piece, last) = self.at.last().unwrap();
        if pos >= last {
            self.at.push((to.0, piece, pos));
            self.end = to;
        } else {
            self.at.push((to.0, piece, last));
        }
    }

    /// The part's run; none for a part that goes nowhere (a line turning
    /// back as soon as it starts).
    fn finish(self, g: &Graph, m: &Metric, cols: &[Column]) -> Option<Run> {
        let (first, last) = (self.at[0].0, self.at[self.at.len() - 1].0);
        if cols[last].along <= cols[first].along {
            return None;
        }
        let found = Found {
            weight: 0.0,
            same_edge: self.des.len() == 1,
            des: self.des,
            sides: Vec::new(),
            settled: 0,
        };
        let end = cols[self.end.0].snap(g, self.end.1);
        let route = route::assemble(g, m, &found, &self.start, &end);
        let mut cum = vec![0.0];
        for w in route.coords.windows(2) {
            cum.push(cum.last().unwrap() + haversine(w[0], w[1]));
        }
        let mut table = Vec::with_capacity(self.at.len());
        let mut previous = 0.0f64;
        for &(c, piece, pos) in &self.at {
            let a = route.piece_first[piece];
            let b = a + route.pieces[piece].pts.len() - 1;
            let offset = if piece == 0 { pos - self.start_pos } else { pos };
            let d = (cum[a] + offset).clamp(cum[a], cum[b]).max(previous);
            previous = d;
            table.push((d, cols[c].at));
        }
        Some(Run {
            route,
            table,
            from: cols[first].at,
            to: cols[last].upto,
            from_m: cols[first].along,
            to_m: cols[last].along,
            joined: false,
            start: self.start,
            end,
        })
    }
}

/// A chain of matched points as runs: one route, or more where the line
/// turns back in the middle of a stretch (a route can only turn at a
/// junction); none when it's too short to trust.
fn chain(ways: &mut Ways, cols: &[Column], layers: &[(usize, Vec<(f64, u32)>)], length: f64, residuals: &mut Vec<f64>) -> Result<Vec<Run>, SearchStopped> {
    let (first, last) = (layers[0].0, layers[layers.len() - 1].0);
    let (from_m, to_m) = (cols[first].along, cols[last].along);
    let whole = from_m <= 0.0 && to_m >= length - 1e-6;
    if to_m - from_m < MIN_RUN_M && !whole || layers.len() < 2 {
        return Ok(Vec::new());
    }
    let costs = &layers[layers.len() - 1].1;
    let Some(mut idx) = (0..costs.len())
        .filter(|&i| costs[i].0.is_finite())
        .min_by(|&a, &b| costs[a].0.total_cmp(&costs[b].0))
    else {
        return Ok(Vec::new());
    };
    let mut chosen = Vec::with_capacity(layers.len());
    for (col, layer) in layers.iter().rev() {
        chosen.push((*col, idx));
        idx = layer[idx].1 as usize;
    }
    chosen.reverse();
    residuals.extend(chosen.iter().filter(|&&(c, _)| cols[c].vertex).map(|&(c, i)| f64::from(cols[c].states[i].dist)));
    let (g, m) = (ways.g, ways.m);
    let state = |(c, i): (usize, usize)| &cols[c].states[i];
    let s0 = state(chosen[0]);
    let mut runs = Vec::new();
    let mut part = Part::new(chosen[0].0, s0.de, s0.pos, cols[chosen[0].0].snap(g, chosen[0].1), chosen[0]);
    for w in chosen.windows(2) {
        let (s, t) = (state(w[0]), state(w[1]));
        let line_m = cols[w[1].0].along - cols[w[0].0].along;
        let Some((_, how)) = ways.step(s, t, line_m, f64::INFINITY, cols[w[1].0].doubt)? else {
            unreachable!("a chosen move can be made");
        };
        match how {
            Move::Via => {
                let bound = ways.bound(s, t, line_m);
                part.des.extend(ways.path(g.head(s.de), g.tail(t.de), bound)?);
                part.des.push(t.de);
                part.at.push((w[1].0, part.des.len() - 1, t.pos));
                part.end = w[1];
            }
            Move::Along => part.along(t.pos, w[1]),
            Move::Reverse => {
                // Where this part ends, the next sets off the other way.
                let (end, &(_, _, pos)) = (part.end, part.at.last().unwrap());
                runs.extend(part.finish(g, m, cols).map(|r| Run { joined: !runs.is_empty(), ..r }));
                part = Part::new(w[0].0, t.de, ways.len(t.de) - pos, cols[end.0].snap(g, end.1), end);
                part.along(t.pos, w[1]);
            }
        }
    }
    runs.extend(part.finish(g, m, cols).map(|r| Run { joined: !runs.is_empty(), ..r }));
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::kinds::{BUSY, RoadClass};
    use crate::test_support as support;

    /// A 21 x 21 grid of quiet streets (blocks about 87 m by 89 m), with a
    /// busy road beside the street along y = 5, 6 m north of it, joining it
    /// at x = 3 and x = 12.
    fn grid() -> Graph {
        let nodes: Vec<_> = (0..21)
            .flat_map(|y| (0..21).map(move |x| [-900_000_000 + x * 10000, 380_000_000 + y * 8000]))
            .collect();
        let mut n = support::Network::new(&nodes);
        for y in 0..21 {
            for x in 0..21 {
                let a = y * 21 + x;
                if x < 20 {
                    n.edge(a, a + 1);
                }
                if y < 20 {
                    n.edge(a, a + 21);
                }
            }
        }
        let (a, b) = (5 * 21 + 3, 5 * 21 + 12);
        let north = (6.0 / 110_540.0 * 1e7) as i32;
        let (pa, pb) = (n.nodes[a as usize], n.nodes[b as usize]);
        let road = n.edge(a, b);
        road.shape = vec![pa, [pa[0] + 1000, pa[1] + north], [pb[0] - 1000, pb[1] + north], pb];
        road.way.road_class = RoadClass::Primary as u8;
        road.way.level = BUSY;
        n.build()
    }

    #[test]
    fn refining_takes_the_models_way_on_a_noisy_line_and_keeps_an_exact_one() {
        let g = grid();
        let m = Metric::lazy(&g, support::unsided(Params::builtin("safer", None).unwrap()));
        let snapper = Snapper::new(&g);
        // Exactly along the busy road, every 5 m.
        let line: Vec<[f64; 2]> = (0..=200)
            .map(|k| {
                let x = 2.0 + f64::from(k) * 0.055;
                let north = if (3.0..=12.0).contains(&x) { 6.0 } else { 0.0 };
                [-90.0 + x * 0.001, 38.004 + north / 110_540.0]
            })
            .collect();
        let control = SearchControl::default();
        let matched = match_line(&g, &m, &snapper, &line, &control, None).unwrap();
        assert_eq!(matched.runs.len(), 1);
        let run = &matched.runs[0];
        let busy = |r: &Run| r.route.pieces.iter().filter(|p| g.way_of(p.de).level == BUSY).map(|p| p.len).sum::<f64>();
        assert!(busy(run) > 700.0, "the line is on the busy road: {} m", busy(run));
        let mut ways = Ways {
            g: &g,
            m: &m,
            control: &control,
            trees: Nodes::default(),
            settled: 0,
            noise: 1.0,
            prior: MODEL_PRIOR,
        };
        let mut search = Search::new(&g);
        let spreads = |sigma: f64| -> Vec<(f64, f64)> { (0..=20).map(|i| (run.from_m + (run.to_m - run.from_m) * f64::from(i) / 20.0, sigma)).collect() };
        // As noisy as can be: Calm's own way along the line, the quiet street 6 m off.
        let better = refine(&mut ways, &mut search, &line, run, &spreads(SIGMA_MAX_M))
            .unwrap()
            .expect("Calm's way along the line");
        assert!(busy(&better) < 1.0, "{} m busy", busy(&better));
        assert_eq!(
            (better.from, better.to, better.start.edge, better.end.edge),
            (run.from, run.to, run.start.edge, run.end.edge)
        );
        assert!(better.table.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1));
        assert!(better.table.iter().all(|&(_, at)| (run.from..=run.to).contains(&at)));
        // A line that lies on its streets: straying costs most, the match stands.
        ways.noise = 0.0;
        let kept = refine(&mut ways, &mut search, &line, run, &spreads(SIGMA_MIN_M)).unwrap();
        assert!(kept.is_none_or(|r| busy(&r) > 700.0));
    }

    #[test]
    fn states_stay_small() {
        // A 300 km line of 10,000 points has some 700,000 (it was 104 bytes
        // each with a whole Snap).
        assert!(size_of::<State>() <= 40, "{} bytes", size_of::<State>());
    }

    #[test]
    fn near_is_bounded_by_length_not_box() {
        // 100 km on the diagonal as two points: cells in proportion to its length.
        let line = [[-90.0, 38.0], [-89.2, 38.63]];
        let near = Near::new(&line);
        assert!(near.cells.len() < 30_000, "{} cells", near.cells.len());
        let (d, along) = near.distance([-89.6, 38.315]);
        assert!(d < 100.0 && (along - 50_000.0).abs() < 2_000.0, "{d} m, {along} m along");
        assert_eq!(near.distance([-89.6, 38.5]).0, f64::INFINITY);
    }
}
