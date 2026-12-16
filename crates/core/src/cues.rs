//! Cues for a turn: which opening it is on its side ("take the 2nd
//! left"), counted only where the count is sure, and the corner's facts a
//! landmark is picked by. Where the street turned onto has no name, a
//! distance is all a rider has otherwise ("left in 200 m"), and in an old
//! city's lanes the corners come every 30 m.
//!
//! The count is of the openings on the turn's side at the junctions passed
//! since the previous step, plus the one turned into. An opening counts
//! when it looks like a street from the saddle (a road of any class, a
//! public alley or a service road: not a path, sidewalk, crosswalk,
//! driveway or private road), the traveller may go into it (by bike, ride
//! into it that way, not push against a one-way), and it isn't straight
//! ahead (`SIDE_MIN`). Two arms of one name within `MERGE_M` along the route
//! are one street (a divided street's carriageways). A turn onto a path
//! counts paths instead, by the same rules.
//!
//! The count is given only when it's sure: at most the 3rd; no second
//! opening of the counted kind on the turn's side at its own junction; the
//! same number counting every opening seen (one-ways against the rider
//! included), so a no-entry street between can't be counted one way by the
//! rider and the other by the engine; and not along a mapped sidewalk,
//! crosswalk or path beside a street, where the side streets meet the
//! street rather than the route. Where the count from the previous step
//! fails, it starts at the last named street crossed in the step instead,
//! at most the 2nd ("the 1st left after Wayne Avenue").
//!
//! Everything here reads facts every graph carries: the junctions' arms, each
//! arm's class, access bits and name, and what the route itself runs on.

use crate::cost::Metric;
use crate::geo::{haversine, longitude_delta, to_deg};
use crate::graph::{self, Graph, WayInfo};
use crate::instructions::Instr;
use crate::kinds::RoadClass;
use crate::route::{Piece, Route};

/// Radians either side of straight ahead (17°) within which an arm is a
/// fork, said by a keep, rather than a side street.
pub const SIDE_MIN: f64 = 0.3;
/// Two arms of one name on one side this close along the route (metres)
/// are one street: a divided street's carriageways, a street offset by a
/// few metres.
pub const MERGE_M: f64 = 20.0;
/// The highest count given: past the 3rd, riders lose count.
pub const MAX_COUNT: u8 = 3;
/// The highest count given from a named street crossed.
pub const MAX_AFTER: u8 = 2;
/// An arm's direction is judged by its first point at least this far out
/// (metres): a short first segment can point anywhere.
const ARM_POINT_M: f64 = 5.0;

/// What kind of way an arm is, as a rider at the junction sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A road of any class, motorway to living street.
    Street,
    /// A public alley (`service=alley`).
    Alley,
    /// Any other public service road.
    Service,
    /// A path of its own: a cycleway, footway, track, steps and the like.
    Path,
    /// A road closed to everyone.
    Closed,
    /// A service road closed to everyone: a driveway.
    Driveway,
    /// A private service road.
    Private,
    /// A crosswalk.
    Crossing,
    /// A mapped sidewalk.
    Sidewalk,
    Other,
}

/// What a count counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counts {
    /// Streets, public alleys and service roads.
    Streets,
    /// Paths.
    Paths,
}

impl Counts {
    pub fn name(self) -> &'static str {
        match self {
            Counts::Streets => "streets",
            Counts::Paths => "paths",
        }
    }
}

impl Kind {
    pub fn of(w: &WayInfo) -> Kind {
        use RoadClass as R;
        match w.rc() {
            R::Motorway | R::Trunk | R::Primary | R::Secondary | R::Tertiary | R::Residential | R::Unclassified | R::LivingStreet | R::Road => {
                if w.has3(graph::W3_CLOSED) { Kind::Closed } else { Kind::Street }
            }
            R::Service => {
                if w.has3(graph::W3_CLOSED) {
                    Kind::Driveway
                } else if w.has3(graph::W3_PRIVATE) {
                    Kind::Private
                } else if w.has3(graph::W3_ALLEY) {
                    Kind::Alley
                } else {
                    Kind::Service
                }
            }
            r if r.is_path() => {
                if w.has2(graph::W2_CROSSING) {
                    Kind::Crossing
                } else if w.has2(graph::W2_SIDEWALK) {
                    Kind::Sidewalk
                } else {
                    Kind::Path
                }
            }
            _ => Kind::Other,
        }
    }

    /// The count an arm of this kind takes part in, if any.
    pub fn counts(self) -> Option<Counts> {
        match self {
            Kind::Street | Kind::Alley | Kind::Service => Some(Counts::Streets),
            Kind::Path => Some(Counts::Paths),
            _ => None,
        }
    }
}

/// A way out of a junction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Arm {
    /// Radians from the heading ridden in on, positive to the left.
    pub angle: f64,
    pub kind: Kind,
    /// Whether the traveller may go into it: by bike, ride into it that
    /// way (pushing against a one-way doesn't count); on foot, walk it.
    pub enter: bool,
    /// Its name in the graph's strings, 0 for none.
    pub name: u32,
}

impl Arm {
    /// Some(true) on the left, Some(false) on the right, None near straight ahead.
    pub fn side(&self) -> Option<bool> {
        if self.angle >= SIDE_MIN {
            Some(true)
        } else if self.angle <= -SIDE_MIN {
            Some(false)
        } else {
            None
        }
    }
}

/// A junction the route passed between the previous step and a turn.
#[derive(Clone, Debug)]
pub struct Passed {
    /// Metres back along the route from the turn's junction.
    pub back: f64,
    pub node: u32,
    pub at: [f64; 2],
    /// Its arms, the route's own two left out.
    pub arms: Vec<Arm>,
}

/// A turn step's junction, as the cues read it.
#[derive(Clone, Debug)]
pub struct Turn {
    /// A left (else a right).
    pub left: bool,
    /// The junction.
    pub node: u32,
    pub at: [f64; 2],
    /// The direction ridden in on at the junction: radians, east 0, counterclockwise.
    pub heading: f64,
    /// The arm turned into.
    pub target: Arm,
    /// The junction's other arms, the one ridden in on left out.
    pub arms: Vec<Arm>,
    /// The junctions passed since the previous step that have arms of
    /// their own, nearest first.
    pub passed: Vec<Passed>,
    /// The step runs along a mapped sidewalk, a crosswalk, or a path beside a street.
    pub beside: bool,
    /// The other corners a rider could take a landmark at this one for:
    /// the previous step's junction, the corners passed since, and those
    /// straight on past the turn within `AHEAD_M`. A corner is a junction
    /// of three or more streets, alleys, service roads or paths.
    pub corners: Vec<[f64; 2]>,
}

/// How far past a turn's junction, straight on, other corners are looked for (metres).
pub const AHEAD_M: f64 = 70.0;

/// Which opening a turn is on its side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ordinal {
    /// 1 to `MAX_COUNT` (to `MAX_AFTER` with `after`).
    pub n: u8,
    pub counts: Counts,
    /// Counted from this named street crossed in the step (its name in the
    /// graph's strings) rather than from the previous step.
    pub after: Option<u32>,
}

/// Heading orientation: radians, east 0, counterclockwise positive.
fn orientation(a: [f64; 2], b: [f64; 2]) -> f64 {
    let shrink = ((a[1] + b[1]) / 2.0).to_radians().cos();
    (b[1] - a[1]).atan2(shrink * longitude_delta(a[0], b[0]))
}

/// The angle from heading `base` to heading `o`, in (-pi, pi]; positive is left.
pub fn delta(base: f64, o: f64) -> f64 {
    use std::f64::consts::PI;
    let mut d = o - base;
    while d > PI {
        d -= 2.0 * PI;
    }
    while d <= -PI {
        d += 2.0 * PI;
    }
    d
}

/// The heading a piece arrives on: its last segment's.
fn heading_in(p: &Piece) -> f64 {
    let n = p.pts.len();
    orientation(p.pts[n.saturating_sub(2)], p.pts[n - 1])
}

/// The point an arm's direction is judged by, from its tail.
fn arm_point(g: &Graph, de: u32) -> [f64; 2] {
    let pts = g.edge_points((de >> 1) as usize);
    let n = pts.len();
    let at = |i: usize| {
        let p = pts[if de & 1 == 0 { i } else { n - 1 - i }];
        [to_deg(p[0]), to_deg(p[1])]
    };
    let origin = at(0);
    (1..n).map(at).find(|&p| haversine(origin, p) >= ARM_POINT_M).unwrap_or_else(|| at(n - 1))
}

fn arm(g: &Graph, m: &Metric, de: u32, heading: f64, at: [f64; 2]) -> Arm {
    let w = g.way_of(de);
    let ride = w.has(if de & 1 == 1 { graph::W_BIKE_BWD } else { graph::W_BIKE_FWD });
    Arm {
        angle: delta(heading, orientation(at, arm_point(g, de))),
        kind: Kind::of(&w),
        enter: m.usable(de) && (m.p.foot || ride),
        name: w.name,
    }
}

/// The arms at a junction, the stretches ridden in on (`inc`) and out on (`out`) left out.
fn arms_at(g: &Graph, m: &Metric, node: u32, inc: u32, out: Option<u32>, heading: f64) -> Vec<Arm> {
    let at = g.coord(node);
    g.out_arcs(node)
        .iter()
        .filter(|&&a| a >> 1 != inc >> 1 && out.is_none_or(|o| a >> 1 != o >> 1))
        .map(|&a| arm(g, m, a, heading, at))
        .collect()
}

/// Along a mapped sidewalk, a crosswalk, or a path beside a street: the side
/// streets meet the street there, not the route.
fn beside_street(g: &Graph, de: u32) -> bool {
    let w = g.way_of(de);
    w.has2(graph::W2_SIDEWALK | graph::W2_CROSSING) || g.path_name(de >> 1).is_some_and(|p| p.beside != 0)
}

/// The piece a step starts on: the first that starts at coordinate `from`.
fn piece_at(r: &Route, from: usize) -> Option<usize> {
    r.piece_first.binary_search(&from).ok().map(|mut k| {
        // Zero-length pieces share a first point: take the first.
        while k > 0 && r.piece_first[k - 1] == from {
            k -= 1;
        }
        k
    })
}

/// A left or a right (slight, plain or sharp): what a count or a corner landmark describes.
pub fn is_turn(s: &Instr) -> bool {
    matches!(s.sign.abs(), 1..=3) && !s.crossing && s.ferry.is_none()
}

/// Each instruction's turn, where it is one at a junction of the graph.
pub fn turns(g: &Graph, m: &Metric, r: &Route, ins: &[Instr]) -> Vec<Option<Turn>> {
    let mut out = Vec::with_capacity(ins.len());
    out.push(None);
    for w in ins.windows(2) {
        out.push(turn(g, m, r, &w[0], &w[1]));
    }
    out.truncate(ins.len());
    out
}

fn turn(g: &Graph, m: &Metric, r: &Route, before: &Instr, s: &Instr) -> Option<Turn> {
    if !is_turn(s) {
        return None;
    }
    let (k, k0) = (piece_at(r, s.from)?, piece_at(r, before.from)?);
    // A junction start's empty piece isn't told (`route::steps_view`): the
    // count starts after the junction the trip starts on, not at it.
    let k0 = k0.max(usize::from(crate::route::empty_ends(r).0));
    if k <= k0 || !r.pieces[k].tail_real {
        return None;
    }
    // Out of a roundabout the step before covers the ring and its exit: its
    // nodes aren't openings a rider counts, so no count (the distance stands).
    if r.pieces[k0..k].iter().any(|q| g.way_of(q.de).has(graph::W_ROUNDABOUT)) {
        return None;
    }
    let (p, prev) = (&r.pieces[k], &r.pieces[k - 1]);
    let node = g.tail(p.de);
    let at = g.coord(node);
    let heading = heading_in(prev);
    let mut passed = Vec::new();
    let mut back = 0.0;
    for j in (k0 + 1..k).rev() {
        let q = &r.pieces[j];
        back += q.len;
        if !q.tail_real {
            continue;
        }
        let u = g.tail(q.de);
        let qp = &r.pieces[j - 1];
        let arms = arms_at(g, m, u, qp.de, Some(q.de), heading_in(qp));
        if !arms.is_empty() {
            passed.push(Passed {
                back,
                node: u,
                at: g.coord(u),
                arms,
            });
        }
    }
    let first = &r.pieces[k0.min(k)];
    let corners = (first.tail_real.then(|| g.tail(first.de)).into_iter())
        .chain(passed.iter().map(|j| j.node))
        .filter(|&u| u != node && is_corner(g, u))
        .map(|u| g.coord(u))
        .chain(ahead(g, node, heading, [prev.de >> 1, p.de >> 1]))
        .collect();
    Some(Turn {
        left: s.sign < 0,
        node,
        at,
        heading,
        target: arm(g, m, p.de, heading, at),
        arms: arms_at(g, m, node, prev.de, Some(p.de), heading),
        passed,
        beside: (k0.min(k)..k).any(|j| beside_street(g, r.pieces[j].de)),
        corners,
    })
}

/// A junction of three or more streets, alleys, service roads or paths:
/// somewhere a rider could turn.
fn is_corner(g: &Graph, node: u32) -> bool {
    g.out_arcs(node).iter().filter(|&&a| Kind::of(&g.way_of(a)).counts().is_some()).count() >= 3
}

/// Nearer straight on than this (radians) is the same street going on.
const STRAIGHT: f64 = 0.8;

/// The corners straight on from `node`, heading `heading`, within
/// `AHEAD_M` along the way, the stretches in `skip` (the one ridden in on,
/// the one turned into) not taken.
fn ahead(g: &Graph, node: u32, heading: f64, skip: [u32; 2]) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    let (mut v, mut h, mut walked, mut came) = (node, heading, 0.0, None);
    // A few stretches at most: a corner's within AHEAD_M.
    for _ in 0..16 {
        let at = g.coord(v);
        let next = g
            .out_arcs(v)
            .iter()
            .copied()
            .filter(|&a| Some(a >> 1) != came && (came.is_some() || !skip.contains(&(a >> 1))))
            .map(|a| (a, delta(h, orientation(at, arm_point(g, a))).abs()))
            .filter(|&(_, d)| d < STRAIGHT)
            .min_by(|x, y| x.1.total_cmp(&y.1));
        let Some((a, _)) = next else { break };
        walked += f64::from(g.edge_len((a >> 1) as usize));
        if walked > AHEAD_M {
            break;
        }
        v = g.head(a);
        if is_corner(g, v) {
            out.push(g.coord(v));
        }
        let pts = g.de_points(a);
        h = orientation(pts[pts.len().saturating_sub(2)], pts[pts.len() - 1]);
        came = Some(a >> 1);
    }
    out
}

/// Openings on the turn's side at `passed` (nearest first) that `rule`
/// counts, a street met twice within `MERGE_M` once; and how many the rule
/// counts on that side at the turn's own junction (rivals).
fn count(t: &Turn, passed: &[Passed], rule: impl Fn(&Arm) -> bool) -> (usize, usize) {
    let mut seen: Vec<(f64, u32)> = Vec::new();
    let mut n = 0;
    for j in passed {
        for a in &j.arms {
            if a.side() != Some(t.left) || !rule(a) {
                continue;
            }
            if a.name != 0 && seen.iter().any(|&(b, name)| name == a.name && (b - j.back).abs() <= MERGE_M) {
                continue;
            }
            seen.push((j.back, a.name));
            n += 1;
        }
    }
    let rivals = t.arms.iter().filter(|a| a.side() == Some(t.left) && rule(a)).count();
    (n, rivals)
}

/// The turn's place among the openings of `counts` after `passed`, when
/// it's sure: no rival at the corner, and the same counting every opening
/// seen as counting those the traveller may go into.
fn sure(t: &Turn, passed: &[Passed], counts: Counts) -> Option<usize> {
    let seen = count(t, passed, |a| a.kind.counts() == Some(counts));
    let take = count(t, passed, |a| a.kind.counts() == Some(counts) && a.enter);
    (seen == take && take.1 == 0).then_some(take.0 + 1)
}

/// The turn's ordinal, where it's sure.
pub fn ordinal(t: &Turn) -> Option<Ordinal> {
    let counts = t.target.kind.counts()?;
    if t.beside {
        return None;
    }
    if let Some(n) = sure(t, &t.passed, counts)
        && n <= MAX_COUNT as usize
    {
        return Some(Ordinal {
            n: n as u8,
            counts,
            after: None,
        });
    }
    if counts != Counts::Streets {
        return None;
    }
    // From the last named street crossed in the step.
    let (i, name) = t.passed.iter().enumerate().find_map(|(i, j)| {
        let mut names = j.arms.iter().filter(|a| a.kind == Kind::Street && a.name != 0).map(|a| a.name);
        names.next().map(|first| (i, names.all(|n| n == first).then_some(first)))
    })?;
    let name = name?;
    let n = sure(t, &t.passed[..i], counts)?;
    (n <= MAX_AFTER as usize).then_some(Ordinal {
        n: n as u8,
        counts,
        after: Some(name),
    })
}

/// A step's words with its cues, for a turn onto a way without a name:
/// "Take the 2nd left", "Take the 1st left after Wayne Avenue", "Take the
/// next path on the right", "Turn left at FamilyMart", "Take the 2nd left,
/// at FamilyMart". None when there's no cue to say. `plain` is the step's
/// words without them ("Turn sharp left"); `after` the name `ordinal.after` names.
pub fn text(sign: i32, plain: &str, ordinal: Option<&Ordinal>, after: &str, landmark: Option<&str>) -> Option<String> {
    let side = if sign < 0 { "left" } else { "right" };
    let counted = ordinal.map(|o| {
        let nth = match (o.n, o.after.is_some()) {
            (1, false) => "next",
            (1, true) => "1st",
            (2, _) => "2nd",
            (3, _) => "3rd",
            _ => unreachable!("counts go to 3"),
        };
        match (o.counts, o.after) {
            (Counts::Paths, _) => format!("Take the {nth} path on the {side}"),
            (Counts::Streets, Some(_)) => format!("Take the {nth} {side} after {after}"),
            (Counts::Streets, None) => format!("Take the {nth} {side}"),
        }
    });
    match (counted, landmark) {
        (Some(c), Some(l)) => Some(format!("{c}, at {l}")),
        (Some(c), None) => Some(c),
        (None, Some(l)) => Some(format!("{plain} at {l}")),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arm(angle: f64, kind: Kind) -> Arm {
        Arm {
            angle,
            kind,
            enter: true,
            name: 0,
        }
    }
    const LEFT: f64 = 1.57;
    const RIGHT: f64 = -1.57;

    fn street(angle: f64) -> Arm {
        arm(angle, Kind::Street)
    }

    fn named(angle: f64, name: u32) -> Arm {
        Arm { name, ..street(angle) }
    }

    fn no_entry(angle: f64) -> Arm {
        Arm { enter: false, ..street(angle) }
    }

    fn passed(back: f64, arms: Vec<Arm>) -> Passed {
        Passed {
            back,
            node: 0,
            at: [0.0, 0.0],
            arms,
        }
    }

    /// A left turn onto an unnamed street, after `passed` (nearest first).
    fn left_turn(passed: Vec<Passed>) -> Turn {
        Turn {
            left: true,
            node: 0,
            at: [0.0, 0.0],
            heading: 0.0,
            target: street(LEFT),
            arms: vec![street(0.0)],
            passed,
            beside: false,
            corners: Vec::new(),
        }
    }

    fn n(t: &Turn) -> Option<(u8, Counts, Option<u32>)> {
        ordinal(t).map(|o| (o.n, o.counts, o.after))
    }

    #[test]
    fn the_next_left_counts_only_streets_on_its_side() {
        // Nothing passed: the next left.
        assert_eq!(n(&left_turn(vec![])), Some((1, Counts::Streets, None)));
        // Streets on the right, and straight on, don't count; one on the left does.
        let t = left_turn(vec![
            passed(40.0, vec![street(RIGHT), street(0.1)]),
            passed(80.0, vec![street(LEFT), street(RIGHT)]),
        ]);
        assert_eq!(n(&t), Some((2, Counts::Streets, None)));
        // Alleys and service roads count as streets; paths, crosswalks,
        // sidewalks, driveways and private roads don't.
        let t = left_turn(vec![passed(
            30.0,
            vec![
                arm(LEFT, Kind::Alley),
                arm(LEFT, Kind::Path),
                arm(LEFT, Kind::Crossing),
                arm(LEFT, Kind::Sidewalk),
                arm(LEFT, Kind::Driveway),
                arm(LEFT, Kind::Private),
            ],
        )]);
        assert_eq!(n(&t), Some((2, Counts::Streets, None)));
        let t = left_turn(vec![passed(30.0, vec![arm(LEFT, Kind::Service)]), passed(60.0, vec![street(LEFT)])]);
        assert_eq!(n(&t), Some((3, Counts::Streets, None)));
    }

    #[test]
    fn only_the_third_or_less() {
        let three = vec![passed(30.0, vec![street(LEFT)]), passed(60.0, vec![street(LEFT)])];
        assert_eq!(n(&left_turn(three.clone())), Some((3, Counts::Streets, None)));
        let mut four = three;
        four.push(passed(90.0, vec![street(LEFT)]));
        assert_eq!(n(&left_turn(four)), None);
    }

    #[test]
    fn a_divided_street_is_one_opening() {
        // The same name twice within 20 m along the route: one street.
        let t = left_turn(vec![passed(30.0, vec![named(LEFT, 7)]), passed(45.0, vec![named(LEFT, 7)])]);
        assert_eq!(n(&t), Some((2, Counts::Streets, None)));
        // 30 m apart: two.
        let t = left_turn(vec![passed(30.0, vec![named(LEFT, 7)]), passed(60.0, vec![named(LEFT, 7)])]);
        assert_eq!(n(&t), Some((3, Counts::Streets, None)));
        // Unnamed arms never merge.
        let t = left_turn(vec![passed(30.0, vec![street(LEFT)]), passed(35.0, vec![street(LEFT)])]);
        assert_eq!(n(&t), Some((3, Counts::Streets, None)));
    }

    #[test]
    fn a_rival_at_the_corner_refuses() {
        // A slight and a sharp left at the same junction: which is "the left"?
        let mut t = left_turn(vec![]);
        t.arms.push(street(2.6));
        assert_eq!(n(&t), None);
        // A path there isn't a rival to a street.
        let mut t = left_turn(vec![]);
        t.arms.push(arm(2.6, Kind::Path));
        assert_eq!(n(&t), Some((1, Counts::Streets, None)));
        // Nor is a street on the other side.
        let mut t = left_turn(vec![]);
        t.arms.push(street(RIGHT));
        assert_eq!(n(&t), Some((1, Counts::Streets, None)));
        // A no-entry street at the corner is a rival to the eye: refused.
        let mut t = left_turn(vec![]);
        t.arms.push(no_entry(2.6));
        assert_eq!(n(&t), None);
    }

    #[test]
    fn a_no_entry_street_between_refuses() {
        // The rider might count a one-way against them, or not.
        let t = left_turn(vec![passed(40.0, vec![no_entry(LEFT)])]);
        assert_eq!(n(&t), None);
        // One on the other side doesn't matter.
        let t = left_turn(vec![passed(40.0, vec![no_entry(RIGHT)])]);
        assert_eq!(n(&t), Some((1, Counts::Streets, None)));
    }

    #[test]
    fn not_along_a_sidewalk() {
        let mut t = left_turn(vec![]);
        t.beside = true;
        assert_eq!(n(&t), None);
    }

    #[test]
    fn only_onto_a_street_or_a_path() {
        for kind in [Kind::Crossing, Kind::Sidewalk, Kind::Driveway, Kind::Private, Kind::Closed, Kind::Other] {
            let mut t = left_turn(vec![]);
            t.target = arm(LEFT, kind);
            assert_eq!(n(&t), None, "{kind:?}");
        }
        for kind in [Kind::Alley, Kind::Service] {
            let mut t = left_turn(vec![]);
            t.target = arm(LEFT, kind);
            assert_eq!(n(&t), Some((1, Counts::Streets, None)), "{kind:?}");
        }
    }

    #[test]
    fn onto_a_path_paths_are_counted() {
        // Two streets and a path passed on the left; onto a path: the 2nd path.
        let mut t = left_turn(vec![passed(30.0, vec![street(LEFT), arm(LEFT, Kind::Path)]), passed(60.0, vec![street(LEFT)])]);
        t.target = arm(LEFT, Kind::Path);
        assert_eq!(n(&t), Some((2, Counts::Paths, None)));
        // A path the rider can't go into, between: refused, as for streets.
        let mut t = left_turn(vec![passed(
            30.0,
            vec![Arm {
                enter: false,
                ..arm(LEFT, Kind::Path)
            }],
        )]);
        t.target = arm(LEFT, Kind::Path);
        assert_eq!(n(&t), None);
        // A crosswalk or sidewalk isn't a path counted.
        let mut t = left_turn(vec![passed(30.0, vec![arm(LEFT, Kind::Crossing), arm(LEFT, Kind::Sidewalk)])]);
        t.target = arm(LEFT, Kind::Path);
        assert_eq!(n(&t), Some((1, Counts::Paths, None)));
    }

    #[test]
    fn after_the_last_named_street_crossed() {
        // Five lefts since the previous step; the 3rd nearest crosses Wayne (9).
        let t = left_turn(vec![
            passed(30.0, vec![street(LEFT)]),
            passed(60.0, vec![named(LEFT, 9), named(RIGHT, 9)]),
            passed(90.0, vec![street(LEFT)]),
            passed(120.0, vec![street(LEFT)]),
            passed(150.0, vec![street(LEFT)]),
        ]);
        assert_eq!(n(&t), Some((2, Counts::Streets, Some(9))));
        // A no-entry street before Wayne doesn't matter; one after it does.
        let t = left_turn(vec![passed(30.0, vec![named(LEFT, 9), named(RIGHT, 9)]), passed(60.0, vec![no_entry(LEFT)])]);
        assert_eq!(n(&t), Some((1, Counts::Streets, Some(9))));
        let t = left_turn(vec![
            passed(30.0, vec![no_entry(LEFT)]),
            passed(60.0, vec![named(LEFT, 9), named(RIGHT, 9)]),
            passed(90.0, vec![no_entry(LEFT)]),
        ]);
        assert_eq!(n(&t), None);
        // At most the 2nd after it.
        let t = left_turn(vec![
            passed(30.0, vec![street(LEFT)]),
            passed(60.0, vec![street(LEFT)]),
            passed(90.0, vec![named(LEFT, 9)]),
            passed(120.0, vec![street(LEFT)]),
        ]);
        assert_eq!(n(&t), None);
        // Two names at the junction crossed: which to say? None.
        let t = left_turn(vec![
            passed(30.0, vec![named(LEFT, 9), named(RIGHT, 8)]),
            passed(60.0, vec![street(LEFT)]),
            passed(90.0, vec![street(LEFT)]),
            passed(120.0, vec![street(LEFT)]),
        ]);
        assert_eq!(n(&t), None);
        // Not onto a path.
        let mut t = left_turn(vec![
            passed(30.0, vec![named(LEFT, 9)]),
            passed(60.0, vec![arm(LEFT, Kind::Path)]),
            passed(90.0, vec![arm(LEFT, Kind::Path)]),
            passed(120.0, vec![arm(LEFT, Kind::Path)]),
        ]);
        t.target = arm(LEFT, Kind::Path);
        assert_eq!(n(&t), None);
    }

    #[test]
    fn the_words() {
        let o = |n, counts, after| Ordinal { n, counts, after };
        let s = |sign, ord: Option<Ordinal>, l: Option<&str>| text(sign, "Turn sharp left", ord.as_ref(), "Wayne Avenue", l);
        assert_eq!(s(-2, Some(o(1, Counts::Streets, None)), None).unwrap(), "Take the next left");
        assert_eq!(s(2, Some(o(2, Counts::Streets, None)), None).unwrap(), "Take the 2nd right");
        assert_eq!(
            s(-3, Some(o(1, Counts::Streets, Some(4))), None).unwrap(),
            "Take the 1st left after Wayne Avenue"
        );
        assert_eq!(s(1, Some(o(3, Counts::Paths, None)), None).unwrap(), "Take the 3rd path on the right");
        assert_eq!(s(-3, None, Some("FamilyMart")).unwrap(), "Turn sharp left at FamilyMart");
        assert_eq!(
            s(-2, Some(o(2, Counts::Streets, None)), Some("FamilyMart")).unwrap(),
            "Take the 2nd left, at FamilyMart"
        );
        assert_eq!(s(-2, None, None), None);
    }

    #[test]
    fn kinds_from_the_ways_facts() {
        let mut w = crate::test_support::street();
        assert_eq!(Kind::of(&w), Kind::Street);
        w.flags3 = graph::W3_CLOSED;
        assert_eq!(Kind::of(&w), Kind::Closed);
        w.road_class = RoadClass::Service as u8;
        assert_eq!(Kind::of(&w), Kind::Driveway);
        w.flags3 = graph::W3_PRIVATE;
        assert_eq!(Kind::of(&w), Kind::Private);
        w.flags3 = graph::W3_ALLEY;
        assert_eq!(Kind::of(&w), Kind::Alley);
        w.flags3 = 0;
        assert_eq!(Kind::of(&w), Kind::Service);
        w.road_class = RoadClass::Footway as u8;
        assert_eq!(Kind::of(&w), Kind::Path);
        w.flags2 = graph::W2_SIDEWALK;
        assert_eq!(Kind::of(&w), Kind::Sidewalk);
        w.flags2 = graph::W2_CROSSING;
        assert_eq!(Kind::of(&w), Kind::Crossing);
    }

    /// North along an unnamed street past a left at 100 m and Elm Street
    /// (both sides) at 200 m, then left at 300 m: from the graph's own facts.
    fn grid(one_way_in: bool, sidewalk: bool) -> (&'static Graph, Route) {
        grid_with(one_way_in, sidewalk, false)
    }

    fn grid_with(one_way_in: bool, sidewalk: bool, ring: bool) -> (&'static Graph, Route) {
        use crate::test_support::{Network, at};
        let m100 = 9000;
        let mut net = Network::new(&[
            [0, 0],
            [0, m100],
            [0, 2 * m100],
            [0, 3 * m100],
            [-m100, m100],
            [-m100, 2 * m100],
            [-m100, 3 * m100],
            [0, 4 * m100],
            [m100, 2 * m100],
        ]);
        let first = net.edge(0, 1);
        if ring {
            first.way.flags |= graph::W_ROUNDABOUT;
        }
        net.edge(1, 2).way.flags2 = if sidewalk { graph::W2_SIDEWALK } else { 0 };
        net.edge(2, 3);
        net.edge(3, 7);
        // The left at 100 m, drawn from its far end: one way, into the route, when asked.
        let side = net.edge(4, 1);
        if one_way_in {
            side.way.flags = graph::W_BIKE | graph::W_BIKE_FWD;
        }
        net.edge(2, 5).way.name = 1;
        net.edge(2, 8).way.name = 1;
        net.edge(3, 6);
        let mut g = net.build();
        g.str_offsets = Box::leak(vec![0, 0, 3].into_boxed_slice());
        g.str_bytes = Box::leak(b"Elm".to_vec().into_boxed_slice());
        let g: &'static Graph = Box::leak(Box::new(g));
        let m = Metric::new(g, crate::cost::Params::builtin("safer", None).unwrap());
        let found = crate::search::Found {
            weight: 0.0,
            des: vec![0, 2, 4, 14],
            sides: Vec::new(),
            same_edge: false,
            settled: 0,
        };
        let r = crate::route::assemble(g, &m, &found, &at(g, 0, 0.5), &at(g, 7, 0.5));
        (g, r)
    }

    fn the_turn(g: &Graph, r: &Route) -> Turn {
        let m = Metric::new(g, crate::cost::Params::builtin("safer", None).unwrap());
        let ins = crate::instructions::instructions(g, &m, r);
        assert_eq!(ins.iter().map(|s| s.sign).collect::<Vec<_>>(), [0, -2, 4], "one left, at 300 m");
        let mut all = turns(g, &m, r, &ins);
        assert!(all[0].is_none() && all[2].is_none());
        all.remove(1).expect("the left is a turn")
    }

    #[test]
    fn counted_on_the_map() {
        let (g, r) = grid(false, false);
        let t = the_turn(g, &r);
        assert!(t.left && t.passed.len() == 2 && t.passed[0].back < t.passed[1].back, "nearest first");
        assert_eq!(n(&t), Some((3, Counts::Streets, None)), "Elm's left, the left at 100 m, then this");
        // Both junctions passed are corners; nothing's straight on past the turn.
        assert_eq!(t.corners, vec![g.coord(2), g.coord(1)]);
        // The left at 100 m one way toward the route: a rider may count it or
        // not, so the count starts at Elm Street instead.
        let (g, r) = grid(true, false);
        let t = the_turn(g, &r);
        assert_eq!(n(&t), Some((1, Counts::Streets, Some(1))));
        assert_eq!(g.name(1), "Elm");
        // Along a mapped sidewalk: none.
        let (g, r) = grid(false, true);
        assert_eq!(n(&the_turn(g, &r)), None);
    }

    #[test]
    fn no_count_out_of_a_roundabout() {
        // The trip leaves a ring on its way to the left: the step before the
        // left covers the ring, whose nodes aren't openings, so no count.
        let (g, r) = grid_with(false, false, true);
        let m = Metric::new(g, crate::cost::Params::builtin("safer", None).unwrap());
        let ins = crate::instructions::instructions(g, &m, &r);
        let signs: Vec<i32> = ins.iter().map(|s| s.sign).collect();
        let left = signs.iter().position(|&s| s == -2).expect("still a left");
        let all = turns(g, &m, &r, &ins);
        assert!(all[left].is_none(), "signs {signs:?}");
    }
}
