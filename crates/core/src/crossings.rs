//! Busy crossings in the answer, by segment-intersection geometry rules.
//! These do not price turns or change the route.

use crate::graph::{Graph, W_BRIDGE, W_ROUNDABOUT, W_TUNNEL, W2_AREA, W3_WRONG_BWD, W3_WRONG_FWD, WayInfo};
use crate::kinds::{BUSY, N_SIGNALS, N_STOP, N_STOP_ALL, QUIET, RoadClass};
use bytemuck::{Pod, Zeroable};
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::OnceLock;

const CROSS_M: f64 = 40.0;
const CLEAR_M: f64 = 12.0;
const MIN_ANGLE: f64 = 25.0;
/// Guard band around `sin^2(MIN_ANGLE)` (0.178606195...) to avoid `atan2`
/// except within ~0.001 degrees of the 25-degree threshold.
const SIN2_MIN_ANGLE_LO: f64 = 0.17859;
const SIN2_MIN_ANGLE_HI: f64 = 0.17862;
const SAME_CROSSING_M: f64 = 60.0;
const LIGHT_M: f64 = 25.0;
/// A stop that halts the busy street's traffic this close controls a
/// crossing too, but a stop sign on the busy street nearer than
/// STOP_OWN_M is the junction's own and doesn't say whose traffic stops.
const STOP_M: f64 = 25.0;
const STOP_OWN_M: f64 = 3.0;
const ON_BRIDGE_M: f64 = 4.0;
const CELL_M: f64 = 60.0;
/// The permanent grid only finds candidates; the route's plane decides the tests.
/// Changing it changes the grids graphs store: bump GRIDS.
const CELL_DEG: f64 = 0.001;
const INV_M_PER_DEG_LAT: f64 = 1.0 / 110540.0;
/// Tight-query degree epsilon (~1 cm) so points on a `CELL_DEG` grid boundary
/// always include both adjoining cells regardless of floating-point rounding.
const CELL_QUERY_EPS_DEG: f64 = 1e-7;
/// Plane-space bbox rejection epsilon (1 micrometre) so floating-point
/// boundary intersections or distance hits are never pruned before exact tests.
const BBOX_EPS_M: f64 = 1e-6;

/// The grids a graph stores and the rules baked into them (`street`,
/// `CELL_DEG`, `rounded`, `key`, `stop_grid`), recorded in its meta as
/// `crossing_grids`. 2: graphs store the stop grid too (`cross_stops`).
/// 3: marked car-road graphs exclude bridges no rider can use.
/// On a change to the rules, bump GRIDS and set GRIDS_MIN to it, so older
/// graphs are scanned at start-up instead of trusted; on adding a grid, bump
/// GRIDS only, so older graphs still lend the grids they have.
/// Wrapping longitude cells at the date line changed no label: older
/// grids differ only within a cell of ±180°, and are replaced at the weekly
/// rebuild. A label would rescan every graph at start-up (Europe's lines are
/// gigabytes on spinning disks), and again on a binary rolled back.
pub const GRIDS: u32 = 3;
/// The oldest `crossing_grids` whose grids are still right under today's rules.
pub const GRIDS_MIN: u32 = 3;

type Point = [f64; 2];
/// Cell key, graph stretch (or light node), and segment, in that sort order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Pod, Zeroable)]
pub struct Piece {
    pub key: u64,
    pub owner: u32,
    pub segment: u32,
}
const _: () = assert!(size_of::<Piece>() == 16);

#[derive(Debug, Serialize, PartialEq)]
pub struct Crossing {
    pub index: usize,
    pub coord: Point,
    pub street: String,
    pub light: bool,
    /// Unlit, but the busy street's traffic stops: "all" at an all-way
    /// stop, "approach" where a stop sign on the busy street stops it one way.
    pub stop: Option<&'static str>,
    /// Omitted from this serialized comparison form; the server's answer
    /// carries it.
    #[serde(skip)]
    pub facts: Facts,
    /// Traffic level of the crossed street (`kinds::BUSY` or `kinds::MODERATE`),
    /// derived from the crossed graph ways.
    #[serde(skip)]
    pub level: u8,
    #[serde(flatten)]
    pub ramp: Option<Ramp>,
}

/// The crossed street's facts, for a client's own threshold on
/// which unlit crossings to warn about. Straight from the graph's way facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Facts {
    /// The OSM `highway` value, `_link` kept: "primary", "secondary_link".
    pub class: &'static str,
    /// Lanes as a client's `lanes_both_ways()` counts them (a one-way way's
    /// lanes double); None when `lanes` isn't tagged.
    pub lanes: Option<u16>,
    /// Posted speed in km/h, the higher direction; None when not posted.
    pub maxspeed: Option<f64>,
}

fn class_name(rc: RoadClass, link: bool) -> &'static str {
    if !link {
        return rc.name();
    }
    match rc {
        RoadClass::Motorway => "motorway_link",
        RoadClass::Trunk => "trunk_link",
        RoadClass::Primary => "primary_link",
        RoadClass::Secondary => "secondary_link",
        RoadClass::Tertiary => "tertiary_link",
        _ => rc.name(),
    }
}

fn posted(w: &WayInfo) -> Option<f32> {
    [w.maxspeed_fwd, w.maxspeed_bwd].into_iter().filter(|v| !v.is_nan()).reduce(f32::max)
}

/// Whether the way is one-way for traffic, which is what a client's
/// `lanes_both_ways()` reads from the `oneway` tag. Where the graph has car facts
/// for the way, they say: cars may go only one way along it, whatever bikes may
/// do (a contraflow bike lane doesn't matter). A roundabout is the exception:
/// cars go one way round it tagged or not, and a client counts only a tagged
/// `oneway`. Without car facts, or a record for the way, it's inferred from what
/// the graph does keep (`oneway_inferred`).
fn tagged_oneway(g: &Graph, de: u32) -> bool {
    let w = g.way_of(de);
    match crate::car::way(g, de) {
        Some(c) if !w.has(W_ROUNDABOUT) => (c.fwd == 0) != (c.bwd == 0),
        _ => oneway_inferred(&w),
    }
}

/// The graph without car facts doesn't keep `oneway`. The stored traffic level
/// was worked out from the doubled lanes of a tagged one-way, so where doubling
/// them would have moved the level, the level says. Elsewhere, a way bikes can
/// go only one way along is one-way (not a roundabout). A one-way street that
/// bikes may ride both ways, and doubling doesn't move the level of, reads as
/// two-way.
pub fn oneway_inferred(w: &WayInfo) -> bool {
    let level = |lanes: u8| crate::kinds::traffic_level(w.rc(), w.link != 0, posted(w), Some(lanes));
    let (single, doubled) = (level(w.lanes), level(w.lanes.saturating_mul(2)));
    if single != doubled {
        return w.level == doubled;
    }
    !w.has(W_ROUNDABOUT) && w.has3(W3_WRONG_FWD) != w.has3(W3_WRONG_BWD)
}

/// One way's facts, from either of its directed stretches `de`.
pub fn way_facts(g: &Graph, de: u32) -> Facts {
    let w = g.way_of(de);
    let lanes = (w.lanes > 0).then(|| u16::from(w.lanes) * if tagged_oneway(g, de) { 2 } else { 1 });
    Facts {
        class: class_name(w.rc(), w.link != 0),
        lanes,
        maxspeed: posted(&w).map(|v| (f64::from(v) * 10.0).round() / 10.0),
    }
}

/// The facts of a crossing's group of hits (the crossed stretches): the
/// busiest way's, by highest class, then lanes, then speed.
#[inline(never)]
fn group_facts(g: &Graph, hits: impl IntoIterator<Item = u32>) -> Facts {
    hits.into_iter()
        .map(|e| (g.way_rc_of(e * 2) as u8, way_facts(g, e * 2)))
        .min_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.lanes.unwrap_or(0).cmp(&a.1.lanes.unwrap_or(0)))
                .then(b.1.maxspeed.unwrap_or(0.0).total_cmp(&a.1.maxspeed.unwrap_or(0.0)))
        })
        .map(|best| best.1)
        .expect("a group has a hit")
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Ramp {
    /// Internal identity, retained through ruler and model-hit grouping.
    #[serde(skip)]
    pub way: (i64, u32),
    pub road: &'static str,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ramp: Option<&'static str>,
}

fn rounded(p: [i32; 2]) -> Point {
    p.map(|v| (crate::geo::to_deg(v) * 1e5).round() / 1e5)
}

/// Streets crossings count: trunk to tertiary (no `_link` slip lanes or
/// ramps), moderate or busy, not an area. Graphs store the grids this picks:
/// bump GRIDS when it changes.
fn street(g: &Graph, e: usize) -> bool {
    let de = (e * 2) as u32;
    matches!(
        g.way_rc_of(de),
        RoadClass::Trunk | RoadClass::Primary | RoadClass::Secondary | RoadClass::Tertiary
    ) && {
        let w = g.way_hot_of(de);
        w.level() != QUIET && w.link() == 0 && !w.has2(W2_AREA) && !w.has(W_BRIDGE | W_TUNNEL)
    }
}

/// A bridge can suppress a rider's crossing only if some rider can use it.
/// Unmarked graphs retain the original selection, including closed bridges.
fn bridge(g: &Graph, e: usize) -> bool {
    let de = (e * 2) as u32;
    g.way_has_flag_of(de, W_BRIDGE)
        && (!g.car_roads || g.way_has_flag_of(de, crate::graph::W_BIKE | crate::graph::W_FOOT) || g.way_has3_of(de, crate::graph::W3_PRIVATE))
}

fn name(g: &Graph, e: u32) -> &str {
    let w = g.way_of(e * 2);
    let n = g.name(w.name);
    if n.is_empty() { g.name(w.ref_) } else { n }
}

/// The same inputs as the startup index, exported as JSON for tile-style
/// inspection. A stretch has its own ID: reusing an OSM way ID loses all
/// but its first stretch when deduplicating ways from neighbouring tiles.
pub fn data(g: &Graph, bbox: [f64; 4]) -> Value {
    let inside = |c: Point| c[0] >= bbox[0] && c[1] >= bbox[1] && c[0] <= bbox[2] && c[1] <= bbox[3];
    let (mut streets, mut bridges, mut lights) = (Vec::new(), Vec::new(), Vec::new());
    for e in 0..g.n_edges() {
        let w = g.way_of((e * 2) as u32);
        if !street(g, e) && !bridge(g, e) {
            continue;
        }
        let line: Vec<_> = g.edge_points(e).iter().copied().map(rounded).collect();
        if !line
            .windows(2)
            .any(|p| p[0][0].min(p[1][0]) <= bbox[2] && p[0][0].max(p[1][0]) >= bbox[0] && p[0][1].min(p[1][1]) <= bbox[3] && p[0][1].max(p[1][1]) >= bbox[1])
        {
            continue;
        }
        if bridge(g, e) {
            bridges.push(line);
        } else {
            streets.push(json!([e, name(g, e as u32), if w.level == BUSY { "busy" } else { "moderate" }, line]));
        }
    }
    for v in 0..g.n_nodes() {
        if g.node_flags[v] & u32::from(N_SIGNALS) != 0 {
            let p = rounded(g.node_coord[v]);
            if inside(p) {
                lights.push(p);
            }
        }
    }
    // Stop signs that stop a busy street's traffic: an all-way stop,
    // [lon, lat, 1], or a stop sign on the busy street itself, a node whose
    // every stretch is busy, [lon, lat, 0]. A bare stop on a junction with
    // a quieter street doesn't say whose traffic stops, so it's left out.
    let mut stops = Vec::new();
    for v in 0..g.n_nodes() {
        let f = g.node_flags[v];
        if f & u32::from(N_STOP) == 0 {
            continue;
        }
        let all = f & u32::from(N_STOP_ALL) != 0;
        let arcs = g.out_arcs(v as u32);
        let on_busy = !arcs.is_empty() && arcs.iter().all(|&a| street(g, (a >> 1) as usize) && g.way_of(a).level == BUSY);
        let p = rounded(g.node_coord[v]);
        if (all || on_busy) && inside(p) {
            stops.push(json!([p[0], p[1], u8::from(all)]));
        }
    }
    json!({"streets": streets, "bridges": bridges, "lights": lights, "stops": stops})
}

fn key(x: i32, y: i32) -> u64 {
    ((x as u32 as u64) << 32) | y as u32 as u64
}
fn cell(x: f64) -> i32 {
    (x / CELL_DEG).floor() as i32
}

fn longitude_cell(x: i32) -> i32 {
    const HALF: i32 = (180.0 / CELL_DEG) as i32;
    (x + HALF).rem_euclid(2 * HALF) - HALF
}

#[derive(Default)]
struct Grid {
    /// Cell, graph stretch, segment. Lights use a node and segment zero.
    list: Cow<'static, [Piece]>,
    /// Lazily built O(1) longitude-column bucket directory (zero startup cost).
    buckets: OnceLock<ColumnBuckets>,
}

fn entries(a: Point, b: Point, owner: u32, segment: u32) -> impl Iterator<Item = Piece> {
    let bx = crate::geo::unwrap_longitude(a[0], b[0]);
    (cell(a[0].min(bx))..=cell(a[0].max(bx))).flat_map(move |x| {
        (cell(a[1].min(b[1]))..=cell(a[1].max(b[1]))).map(move |y| Piece {
            key: key(longitude_cell(x), y),
            owner,
            segment,
        })
    })
}

impl Grid {
    fn from_list(list: Cow<'static, [Piece]>) -> Self {
        Self {
            list,
            buckets: OnceLock::new(),
        }
    }

    fn new(g: &Graph, keep: impl Fn(usize) -> bool + Sync) -> Self {
        // Count small edge runs first, then fill disjoint shares of one exact
        // allocation. An unindexed parallel collect can retain its chunks and
        // a second full output buffer together, raising large builds' peak.
        const RUN: usize = 4096;
        let pieces = |e| {
            g.edge_points(e)
                .windows(2)
                .enumerate()
                .flat_map(move |(i, p)| entries(rounded(p[0]), rounded(p[1]), e as u32, i as u32))
        };
        let counts: Vec<usize> = (0..g.n_edges().div_ceil(RUN))
            .into_par_iter()
            .map(|run| {
                (run * RUN..((run + 1) * RUN).min(g.n_edges()))
                    .filter(|&e| keep(e))
                    .map(|e| pieces(e).count())
                    .sum()
            })
            .collect();
        let mut list = vec![Piece::zeroed(); counts.iter().sum()];
        rayon::scope(|scope| {
            let mut rest = list.as_mut_slice();
            for (run, count) in counts.into_iter().enumerate() {
                let (share, next) = rest.split_at_mut(count);
                rest = next;
                let (keep, pieces) = (&keep, &pieces);
                scope.spawn(move |_| {
                    let mut at = 0;
                    for e in (run * RUN..((run + 1) * RUN).min(g.n_edges())).filter(|&e| keep(e)) {
                        for piece in pieces(e) {
                            share[at] = piece;
                            at += 1;
                        }
                    }
                    debug_assert_eq!(at, share.len());
                });
            }
        });
        list.par_sort_unstable();
        Self::from_list(Cow::Owned(list))
    }

    /// Acquire a borrow of the grid's pieces and lazily built bucket directory
    /// once per route query so hot loops avoid repeated `OnceLock` checks.
    #[inline]
    fn view(&self) -> GridView<'_> {
        let list = &self.list;
        let buckets = if list.len() >= BUCKET_MIN_LEN && list.len() <= u32::MAX as usize {
            Some(self.buckets.get_or_init(|| ColumnBuckets::build(list)))
        } else {
            None
        };
        GridView { list, buckets }
    }
}

#[derive(Clone, Copy)]
struct GridView<'a> {
    list: &'a [Piece],
    buckets: Option<&'a ColumnBuckets>,
}
impl<'a> GridView<'a> {
    /// Return the slice of pieces in column `x` covering latitude cells `s..=n`,
    /// using `cursor`'s recent column ranges, O(1) longitude buckets, and
    /// branchless/exponential search to exploit spatial locality along a route.
    #[inline]
    fn column_slice(self, x: i32, s: i32, n: i32, cursor: &mut GridCursor) -> &'a [Piece] {
        let list = self.list;
        if list.is_empty() {
            return &[];
        }
        let slot = &mut cursor.hints[(x as usize) & (GRID_HINTS - 1)];
        if slot.x == x && slot.s <= slot.n {
            if slot.s == s && slot.n == n {
                return &list[slot.from..slot.to];
            }
            if slot.from == slot.to && s >= slot.s && n <= slot.n {
                return &[];
            }
            let from = if slot.s == s {
                slot.from
            } else {
                lower_bound_hint(list, slot.from, key(x, s))
            };
            let to = upper_bound_gallop(list, from, key(x, n));
            *slot = ColHint { x, s, n, from, to };
            return &list[from..to];
        }
        let lo_key = key(x, s);
        let hi_key = key(x, n);
        let (from, to) = if let Some(buckets) = self.buckets {
            let (lo, hi) = buckets.bounds(x);
            if lo == hi {
                *slot = ColHint {
                    x,
                    s: i32::MIN,
                    n: i32::MAX,
                    from: lo,
                    to: lo,
                };
                return &[];
            }
            let from = lo + branchless_lower_bound(&list[lo..hi], lo_key);
            let to = upper_bound_gallop(&list[..hi], from, hi_key);
            (from, to)
        } else {
            let from = branchless_lower_bound(list, lo_key);
            let to = upper_bound_gallop(list, from, hi_key);
            (from, to)
        };
        *slot = ColHint { x, s, n, from, to };
        &list[from..to]
    }
}

const GRID_HINTS: usize = 8;
const BUCKET_MIN_LEN: usize = 1024;
const MAX_BUCKETS_PER_HALF: usize = 8192;

struct HalfBuckets {
    min_x: u32,
    max_x: u32,
    shift: u32,
    starts: Box<[u32]>,
}
impl HalfBuckets {
    fn build(list: &[Piece], base: usize, end: usize) -> HalfRange {
        let len = end - base;
        if len == 0 {
            return HalfRange::Empty(base);
        }
        if len < BUCKET_MIN_LEN {
            return HalfRange::Full(base, end);
        }
        let min_x = (list[base].key >> 32) as u32;
        let max_x = (list[end - 1].key >> 32) as u32;
        let span = (max_x - min_x) as usize + 1;
        let mut shift = 0u32;
        while span.div_ceil(1usize << shift) > MAX_BUCKETS_PER_HALF {
            shift += 1;
        }
        let n_buckets = span.div_ceil(1usize << shift);
        let mut starts = vec![0u32; n_buckets + 1];
        starts[0] = base as u32;
        starts[n_buckets] = end as u32;
        let mut prev = base;
        let half = &list[..end];
        for (b, slot) in starts.iter_mut().enumerate().take(n_buckets).skip(1) {
            let bucket_x = min_x + ((b as u32) << shift);
            let target = u64::from(bucket_x) << 32;
            prev = lower_bound_hint(half, prev, target);
            *slot = prev as u32;
        }
        HalfRange::Bucketed(Self {
            min_x,
            max_x,
            shift,
            starts: starts.into_boxed_slice(),
        })
    }

    #[inline]
    fn bounds(&self, x_u32: u32) -> (usize, usize) {
        if x_u32 < self.min_x {
            let base = self.starts[0] as usize;
            return (base, base);
        }
        if x_u32 > self.max_x {
            let end = self.starts[self.starts.len() - 1] as usize;
            return (end, end);
        }
        let b = ((x_u32 - self.min_x) >> self.shift) as usize;
        (self.starts[b] as usize, self.starts[b + 1] as usize)
    }
}

enum HalfRange {
    Empty(usize),
    Full(usize, usize),
    Bucketed(HalfBuckets),
}
impl HalfRange {
    #[inline]
    fn bounds(&self, x_u32: u32) -> (usize, usize) {
        match self {
            HalfRange::Empty(at) => (*at, *at),
            HalfRange::Full(lo, hi) => (*lo, *hi),
            HalfRange::Bucketed(h) => h.bounds(x_u32),
        }
    }
}

/// Direct-indexed longitude-column bucket directory split at the prime meridian
/// (where `x as u32` wraps between non-negative and negative cells).
struct ColumnBuckets {
    pos: HalfRange,
    neg: HalfRange,
}
impl ColumnBuckets {
    #[cold]
    #[inline(never)]
    fn build(list: &[Piece]) -> Self {
        let neg_start = list.partition_point(|p| (p.key >> 32) < 0x8000_0000);
        Self {
            pos: HalfBuckets::build(list, 0, neg_start),
            neg: HalfBuckets::build(list, neg_start, list.len()),
        }
    }

    #[inline]
    fn bounds(&self, x: i32) -> (usize, usize) {
        let x_u32 = x as u32;
        if x >= 0 { self.pos.bounds(x_u32) } else { self.neg.bounds(x_u32) }
    }
}

#[derive(Clone, Copy)]
struct ColHint {
    x: i32,
    s: i32,
    n: i32,
    from: usize,
    to: usize,
}
impl Default for ColHint {
    fn default() -> Self {
        Self {
            x: i32::MIN,
            s: 0,
            n: -1,
            from: 0,
            to: 0,
        }
    }
}

/// Per-grid spatial lookup cache reused across consecutive queries along a route.
#[derive(Default)]
struct GridCursor {
    hints: [ColHint; GRID_HINTS],
}

/// Exact `slice.partition_point(|p| p.key < target)` implemented branchlessly
/// so LLVM emits conditional selects instead of unpredictable branches.
#[inline]
fn branchless_lower_bound(slice: &[Piece], target: u64) -> usize {
    let mut base = 0usize;
    let mut len = slice.len();
    if len == 0 {
        return 0;
    }
    while len > 1 {
        let half = len >> 1;
        let mid = base + half;
        base = if slice[mid].key < target { mid } else { base };
        len -= half;
    }
    base + usize::from(slice[base].key < target)
}

/// Exact `slice.partition_point(|p| p.key <= target)` implemented branchlessly.
#[inline]
fn branchless_upper_bound(slice: &[Piece], target: u64) -> usize {
    let mut base = 0usize;
    let mut len = slice.len();
    if len == 0 {
        return 0;
    }
    while len > 1 {
        let half = len >> 1;
        let mid = base + half;
        base = if slice[mid].key <= target { mid } else { base };
        len -= half;
    }
    base + usize::from(slice[base].key <= target)
}

/// Exact `list.partition_point(|p| p.key < target)` accelerated by bidirectional
/// exponential (galloping) search starting from `hint`.
#[inline]
fn lower_bound_hint(list: &[Piece], hint: usize, target: u64) -> usize {
    let n = list.len();
    if n == 0 {
        return 0;
    }
    let pos = hint.min(n - 1);
    if list[pos].key < target {
        let mut lo = pos;
        let mut step = 1usize;
        let mut hi = pos + 1;
        while hi < n && list[hi].key < target {
            lo = hi;
            step <<= 1;
            hi = pos.saturating_add(step);
        }
        let hi = hi.min(n);
        lo + 1 + branchless_lower_bound(&list[lo + 1..hi], target)
    } else {
        if pos == 0 || list[pos - 1].key < target {
            return pos;
        }
        let mut hi = pos;
        let mut step = 1usize;
        let mut lo = pos - 1;
        while lo > 0 && list[lo].key >= target {
            hi = lo;
            step <<= 1;
            lo = pos.saturating_sub(step);
        }
        if list[lo].key >= target {
            0
        } else {
            lo + 1 + branchless_lower_bound(&list[lo + 1..hi], target)
        }
    }
}

/// Exact `from + list[from..].partition_point(|p| p.key <= hi_key)` accelerated
/// by a short cache-line scan then forward galloping (typical spans are 0–5 pieces).
#[inline]
fn upper_bound_gallop(list: &[Piece], from: usize, hi_key: u64) -> usize {
    let n = list.len();
    let mut p = from;
    let fast_end = (from + 4).min(n);
    while p < fast_end {
        if list[p].key > hi_key {
            return p;
        }
        p += 1;
    }
    if p >= n || list[p].key > hi_key {
        return p;
    }
    let mut lo = p;
    let mut step = 4usize;
    let mut hi = p.saturating_add(step);
    while hi < n && list[hi].key <= hi_key {
        lo = hi;
        step <<= 1;
        hi = p.saturating_add(step);
    }
    let hi = hi.min(n);
    lo + 1 + branchless_upper_bound(&list[lo + 1..hi], hi_key)
}

/// Conservative `[i32; 2]` microdegree bounds for rejecting distant segments
/// before `rounded()` and `Plane::at()`. Disabled near the antimeridian.
#[derive(Clone, Copy)]
struct IntBBox {
    lon_lo: i32,
    lon_hi: i32,
    lat_lo: i32,
    lat_hi: i32,
}
impl IntBBox {
    #[inline]
    fn from_deg(origin_lon: f64, min_lon: f64, max_lon: f64, min_lat: f64, max_lat: f64) -> Option<Self> {
        if !(min_lon > -179.0 && max_lon < 179.0 && min_lon - origin_lon > -79.0 && max_lon - origin_lon < 79.0 && min_lat > -90.5 && max_lat < 90.5) {
            return None;
        }
        // `rounded()` moves each coordinate by at most 50 units (0.5e-5 deg);
        // 200 units (2e-5 deg ~ 2 m) leaves ample safety margin.
        const MARGIN: i32 = 200;
        Some(Self {
            lon_lo: (min_lon * 1e7).floor() as i32 - MARGIN,
            lon_hi: (max_lon * 1e7).ceil() as i32 + MARGIN,
            lat_lo: (min_lat * 1e7).floor() as i32 - MARGIN,
            lat_hi: (max_lat * 1e7).ceil() as i32 + MARGIN,
        })
    }
    #[inline]
    fn from_plane(plane: Plane, x0: f64, x1: f64, y0: f64, y1: f64) -> Option<Self> {
        Self::from_deg(
            plane.origin_lon,
            x0 * plane.inv_kx,
            x1 * plane.inv_kx,
            y0 * INV_M_PER_DEG_LAT,
            y1 * INV_M_PER_DEG_LAT,
        )
    }
    #[inline(always)]
    fn overlaps_seg(self, p0: [i32; 2], p1: [i32; 2]) -> bool {
        if p0[1].max(p1[1]) < self.lat_lo || p0[1].min(p1[1]) > self.lat_hi {
            return false;
        }
        // Antimeridian-wrapping segments bypass raw longitude bounds and fall
        // through to exact `Plane::at` projection.
        if (i64::from(p1[0]) - i64::from(p0[0])).abs() >= 1_000_000_000 {
            return true;
        }
        p0[0].max(p1[0]) >= self.lon_lo && p0[0].min(p1[0]) <= self.lon_hi
    }
    #[inline(always)]
    fn contains_point(self, p: [i32; 2]) -> bool {
        p[0] >= self.lon_lo && p[0] <= self.lon_hi && p[1] >= self.lat_lo && p[1] <= self.lat_hi
    }
}

/// Tight grid cell window covering plane box `[x0, x1] x [y0, y1]`, split at
/// the equator because `key(x, y)` stores `y as u32`.
#[inline]
fn cell_box(plane: Plane, x0: f64, x1: f64, y0: f64, y1: f64) -> (i32, i32, [(i32, i32); 2], usize) {
    let west = cell(x0 * plane.inv_kx - CELL_QUERY_EPS_DEG);
    let east = cell(x1 * plane.inv_kx + CELL_QUERY_EPS_DEG);
    let south = cell(y0 * INV_M_PER_DEG_LAT - CELL_QUERY_EPS_DEG);
    let north = cell(y1 * INV_M_PER_DEG_LAT + CELL_QUERY_EPS_DEG);
    if south < 0 && north >= 0 {
        (west, east, [(south, -1), (0, north)], 2)
    } else {
        (west, east, [(south, north), (0, 0)], 1)
    }
}

/// Exact Python `CELL_M` overlap check and first-visited cell `(x, y)` for
/// tie-breaking coincident hits.
#[inline]
fn cell_m_overlap(a: Point, b: Point, pad: f64, sa: Point, sb: Point) -> Option<(i32, i32)> {
    let lo0 = (a[0].min(b[0]) - pad).div_euclid(CELL_M) as i32;
    let lo1 = (a[1].min(b[1]) - pad).div_euclid(CELL_M) as i32;
    let hi0 = (a[0].max(b[0]) + pad).div_euclid(CELL_M) as i32;
    let hi1 = (a[1].max(b[1]) + pad).div_euclid(CELL_M) as i32;
    let x = lo0.max((sa[0].min(sb[0]) / CELL_M).floor() as i32);
    let y = lo1.max((sa[1].min(sb[1]) / CELL_M).floor() as i32);
    (x <= hi0.min((sa[0].max(sb[0]) / CELL_M).floor() as i32) && y <= hi1.min((sa[1].max(sb[1]) / CELL_M).floor() as i32)).then_some((x, y))
}

#[derive(Default)]
pub struct Index {
    streets: Grid,
    bridges: Grid,
    lights: Grid,
    /// Stop signs that can halt a busy street's traffic, from node
    /// flags at load: not one of the grids a graph stores.
    stops: Grid,
    ramps: OnceLock<Box<Index>>,
}

/// All-way stops, and stop signs on a busy street (a node whose every
/// stretch is busy), as point pieces; segment 1 marks an all-way stop.
fn stop_grid(g: &Graph) -> Grid {
    let mut list: Vec<Piece> = (0..g.n_nodes())
        .into_par_iter()
        .filter_map(|v| {
            let f = g.node_flags[v];
            if f & u32::from(N_STOP) == 0 {
                return None;
            }
            let all = f & u32::from(N_STOP_ALL) != 0;
            let arcs = g.out_arcs(v as u32);
            let on_busy = !arcs.is_empty() && arcs.iter().all(|&a| street(g, (a >> 1) as usize) && g.way_level_of(a) == BUSY);
            (all || on_busy).then(|| {
                let p = rounded(g.node_coord[v]);
                Piece {
                    key: key(longitude_cell(cell(p[0])), cell(p[1])),
                    owner: v as u32,
                    segment: u32::from(all),
                }
            })
        })
        .collect();
    list.sort_unstable();
    list.shrink_to_fit();
    Grid::from_list(Cow::Owned(list))
}

impl Index {
    pub fn new(g: &Graph) -> Self {
        let streets = Grid::new(g, |e| street(g, e));
        let bridges = Grid::new(g, |e| bridge(g, e));
        let mut list = Vec::new();
        for (v, &flags) in g.node_flags.iter().enumerate() {
            if flags & u32::from(N_SIGNALS) != 0 {
                let p = rounded(g.node_coord[v]);
                list.push(Piece {
                    key: key(longitude_cell(cell(p[0])), cell(p[1])),
                    owner: v as u32,
                    segment: 0,
                });
            }
        }
        list.sort_unstable();
        list.shrink_to_fit();
        let lights = Grid::from_list(Cow::Owned(list));
        Self {
            streets,
            bridges,
            lights,
            stops: stop_grid(g),
            ramps: OnceLock::new(),
        }
    }

    /// Use the file's grids in place, when they were built under these rules
    /// (GRIDS); otherwise scan. Presence is recorded separately because a
    /// built, empty grid must not trigger a whole-graph scan.
    ///
    /// A graph from GRIDS_MIN on lends what it has: grids 2 only added the stop
    /// grid, so a graph built under 1 lends its other three and has its
    /// stops scanned.
    pub fn from_graph(g: &Graph) -> Self {
        let version = g.meta()["crossing_grids"].as_u64().unwrap_or(0);
        if !(u64::from(GRIDS_MIN)..=u64::from(GRIDS)).contains(&version) {
            return Self::new(g);
        }
        Self {
            streets: Grid::from_list(Cow::Borrowed(g.cross_streets)),
            bridges: Grid::from_list(Cow::Borrowed(g.cross_bridges)),
            lights: Grid::from_list(Cow::Borrowed(g.cross_lights)),
            ramps: OnceLock::new(),
            stops: if version >= 2 {
                Grid::from_list(Cow::Borrowed(g.cross_stops))
            } else {
                stop_grid(g)
            },
        }
    }

    /// What stops the busy traffic near these points (in the plane), if
    /// anything: "all" wins over "approach".
    #[inline(never)]
    fn stop_near(&self, g: &Graph, plane: Plane, points: impl IntoIterator<Item = Point>, cursor: &mut GridCursor) -> Option<&'static str> {
        if self.stops.list.is_empty() {
            return None;
        }
        let stops = self.stops.view();
        let mut found = None;
        for p in points {
            let (x0, x1, y0, y1) = (p[0] - STOP_M, p[0] + STOP_M, p[1] - STOP_M, p[1] + STOP_M);
            let ibbox = IntBBox::from_plane(plane, x0, x1, y0, y1);
            let (west, east, ranges, count) = cell_box(plane, x0, x1, y0, y1);
            for x in west..=east {
                let x = longitude_cell(x);
                for &(s, n) in &ranges[..count] {
                    for &piece in stops.column_slice(x, s, n, cursor) {
                        let raw = g.node_coord[piece.owner as usize];
                        if let Some(bb) = ibbox
                            && !bb.contains_point(raw)
                        {
                            continue;
                        }
                        let q = plane.at(rounded(raw));
                        let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
                        if dx.abs() <= STOP_M && dy.abs() <= STOP_M {
                            let d = dx.hypot(dy);
                            if d <= STOP_M {
                                let all = g.node_flags[piece.owner as usize] & u32::from(N_STOP_ALL) != 0;
                                if all && cell_m_overlap(p, p, STOP_M, q, q).is_some() {
                                    return Some("all");
                                }
                                if !all && d >= STOP_OWN_M && cell_m_overlap(p, p, STOP_M, q, q).is_some() {
                                    found = Some("approach");
                                }
                            }
                        }
                    }
                }
            }
        }
        found
    }

    /// The same at a junction, for a turn across busy traffic.
    pub fn stop_at(&self, g: &Graph, v: u32) -> Option<&'static str> {
        let p = rounded(g.node_coord[v as usize]);
        let plane = Plane::new(p[1].to_radians().cos(), p[0]);
        self.stop_near(g, plane, [plane.at(p)], &mut GridCursor::default())
    }

    pub fn lists(&self) -> [&[Piece]; 3] {
        [&self.streets.list, &self.bridges.list, &self.lights.list]
    }

    /// The stop grid, for the build to store as `cross_stops`.
    pub fn stops(&self) -> &[Piece] {
        &self.stops.list
    }

    /// Retained heap bytes, excluding the graph's existing mapped arrays.
    /// The stop grid is counted apart, in stop_bytes: a graph built under
    /// grids 1 has it scanned at load while lending the other three.
    pub fn stop_bytes(&self) -> usize {
        match &self.stops.list {
            Cow::Owned(list) => list.capacity() * size_of::<Piece>(),
            Cow::Borrowed(_) => 0,
        }
    }

    pub fn bytes(&self) -> usize {
        [&self.streets, &self.bridges, &self.lights]
            .iter()
            .map(|grid| match &grid.list {
                Cow::Owned(list) => list.capacity() * size_of::<Piece>(),
                Cow::Borrowed(_) => 0,
            })
            .sum()
    }

    pub fn entries(&self) -> [usize; 3] {
        [self.streets.list.len(), self.bridges.list.len(), self.lights.list.len()]
    }

    /// Find busy-street crossings along a simplified route line.
    pub fn crossings(&self, g: &Graph, coords: &[Point]) -> Vec<Crossing> {
        self.crossings_on(g, coords, &[])
    }

    /// As crossings(), with spans actually travelled on signalled crossing
    /// ways, positioned along this line as segment index + fraction. Keep
    /// them separate from the node light grid: a nearby crossing arm does
    /// not control this movement. The caller projects original boundaries
    /// onto the simplified line and excludes zero-length pieces. Existing
    /// graphs already store the way flags.
    pub fn crossings_on(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)]) -> Vec<Crossing> {
        self.find(g, coords, signals, false)
    }

    fn ramps_index(&self, g: &Graph) -> &Index {
        self.ramps.get_or_init(|| {
            Box::new(Index {
                streets: Grid::new(g, |e| ramp_street(g, e)),
                // The ramp ruler excludes every highway bridge, including car decks.
                bridges: Grid::new(g, |e| g.way_has_flag_of((e * 2) as u32, W_BRIDGE)),
                lights: Grid::from_list(self.lights.list.clone()),
                stops: Grid::from_list(self.stops.list.clone()),
                ..Index::default()
            })
        })
    }

    /// Prepare only the additional grids; stored streets, bridges, lights
    /// and stops remain borrowed. Servers do this before accepting requests.
    pub fn prepare_ramps(&self, g: &Graph) {
        if g.car_roads {
            let _ = self.ramps_index(g);
        }
    }

    /// Additional ruler hits only, using the ordinary geometry rules.
    pub fn ramp_crossings(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)]) -> Vec<Crossing> {
        if !g.car_roads {
            return Vec::new();
        }
        self.ramps_index(g).find(g, coords, signals, true)
    }

    pub fn ramp_grid_stats(&self) -> (usize, usize) {
        self.ramps.get().map_or((0, 0), |i| (i.streets.list.len() + i.bridges.list.len(), i.bytes()))
    }

    #[inline(never)]
    fn on_bridge(&self, g: &Graph, plane: Plane, query: BridgeQuery, cursor: &mut GridCursor) -> bool {
        let BridgeQuery { p, a, b, rx, ry, r_len2 } = query;
        if self.bridges.list.is_empty() {
            return false;
        }
        let bridges = self.bridges.view();
        let (x0, x1, y0, y1) = (p[0] - ON_BRIDGE_M, p[0] + ON_BRIDGE_M, p[1] - ON_BRIDGE_M, p[1] + ON_BRIDGE_M);
        let ibbox = IntBBox::from_plane(plane, x0, x1, y0, y1);
        let (west, east, ranges, count) = cell_box(plane, x0, x1, y0, y1);
        for x in west..=east {
            let x = longitude_cell(x);
            for &(s, n) in &ranges[..count] {
                for &piece in bridges.column_slice(x, s, n, cursor) {
                    let epts = g.edge_points(piece.owner as usize);
                    let (p0, p1) = (epts[piece.segment as usize], epts[piece.segment as usize + 1]);
                    if let Some(bb) = ibbox
                        && !bb.overlaps_seg(p0, p1)
                    {
                        continue;
                    }
                    let (sa, sb) = (plane.at(rounded(p0)), plane.at(rounded(p1)));
                    if sa[0].max(sb[0]) < x0 - BBOX_EPS_M
                        || sa[0].min(sb[0]) > x1 + BBOX_EPS_M
                        || sa[1].max(sb[1]) < y0 - BBOX_EPS_M
                        || sa[1].min(sb[1]) > y1 + BBOX_EPS_M
                    {
                        continue;
                    }
                    let seg = Seg {
                        a: sa,
                        b: sb,
                        owner: piece.owner,
                    };
                    if seg.distance(p) <= ON_BRIDGE_M && seg.angle_lt_min(a, b, rx, ry, r_len2) && cell_m_overlap(p, p, ON_BRIDGE_M, sa, sb).is_some() {
                        return true;
                    }
                }
            }
        }
        false
    }

    #[inline(never)]
    fn clear_of(&self, g: &Graph, plane: Plane, p: Point, target: ClearTarget<'_>, cursor: &mut GridCursor) -> bool {
        let ClearTarget {
            street,
            owner,
            owner_way,
            ramps,
        } = target;
        let streets = self.streets.view();
        let (x0, x1, y0, y1) = (p[0] - CLEAR_M, p[0] + CLEAR_M, p[1] - CLEAR_M, p[1] + CLEAR_M);
        let ibbox = IntBBox::from_plane(plane, x0, x1, y0, y1);
        let (west, east, ranges, count) = cell_box(plane, x0, x1, y0, y1);
        for x in west..=east {
            let x = longitude_cell(x);
            for &(s, n) in &ranges[..count] {
                for &piece in streets.column_slice(x, s, n, cursor) {
                    let same_owner = piece.owner == owner;
                    if !same_owner {
                        if ramps {
                            if g.edge_way(piece.owner as usize) != owner_way {
                                continue;
                            }
                        } else if street.is_empty() {
                            continue;
                        }
                    }
                    let epts = g.edge_points(piece.owner as usize);
                    let (p0, p1) = (epts[piece.segment as usize], epts[piece.segment as usize + 1]);
                    if let Some(bb) = ibbox
                        && !bb.overlaps_seg(p0, p1)
                    {
                        continue;
                    }
                    if !same_owner && !ramps && g.edge_way(piece.owner as usize) != owner_way && name(g, piece.owner) != street {
                        continue;
                    }
                    let (sa, sb) = (plane.at(rounded(p0)), plane.at(rounded(p1)));
                    if sa[0].max(sb[0]) < x0 - BBOX_EPS_M
                        || sa[0].min(sb[0]) > x1 + BBOX_EPS_M
                        || sa[1].max(sb[1]) < y0 - BBOX_EPS_M
                        || sa[1].min(sb[1]) > y1 + BBOX_EPS_M
                    {
                        continue;
                    }
                    let seg = Seg {
                        a: sa,
                        b: sb,
                        owner: piece.owner,
                    };
                    if seg.distance(p) < CLEAR_M && cell_m_overlap(p, p, CLEAR_M, sa, sb).is_some() {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[inline(never)]
    fn light_near(&self, g: &Graph, plane: Plane, p: Point, cursor: &mut GridCursor) -> bool {
        if self.lights.list.is_empty() {
            return false;
        }
        let lights = self.lights.view();
        let (x0, x1, y0, y1) = (p[0] - LIGHT_M, p[0] + LIGHT_M, p[1] - LIGHT_M, p[1] + LIGHT_M);
        let ibbox = IntBBox::from_plane(plane, x0, x1, y0, y1);
        let (west, east, ranges, count) = cell_box(plane, x0, x1, y0, y1);
        for x in west..=east {
            let x = longitude_cell(x);
            for &(s, n) in &ranges[..count] {
                for &piece in lights.column_slice(x, s, n, cursor) {
                    let raw = g.node_coord[piece.owner as usize];
                    if let Some(bb) = ibbox
                        && !bb.contains_point(raw)
                    {
                        continue;
                    }
                    let q = plane.at(rounded(raw));
                    let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
                    if dx.abs() <= LIGHT_M && dy.abs() <= LIGHT_M && dx.hypot(dy) <= LIGHT_M && cell_m_overlap(p, p, LIGHT_M, q, q).is_some() {
                        return true;
                    }
                }
            }
        }
        false
    }

    #[inline(never)]
    fn collect_hits(&self, g: &Graph, plane: Plane, pts: &[Point], cum: &[f64]) -> Vec<Hit> {
        let streets = self.streets.view();
        let mut street_cursor = GridCursor::default();
        let mut bridge_cursor = GridCursor::default();
        let mut hits = Vec::new();
        let mut seg_hits: Vec<((i32, i32, u32, u32), Hit)> = Vec::new();

        let kx_1e7 = plane.kx * 1e-7;
        const KY_1E7: f64 = 110540.0 * 1e-7;
        // Max angle shift from `rounded()` (+-0.5e-5 deg per coord -> <= 1.57 m)
        // on a >= 10 m segment is <= arcsin(1.57 / 10) = 9.03 deg; 13.94 + 9.03
        // = 22.97 deg < MIN_ANGLE (25 deg), leaving > 2 deg of margin.
        const INT_PAR_MIN_LEN2: f64 = 100.0;
        const INT_PAR_SIN2: f64 = 0.058;

        for (i, w) in pts.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            let length = cum[i + 1] - cum[i];
            if length <= 0.0 {
                continue;
            }
            let lon_a = a[0] * plane.inv_kx;
            let lon_b = b[0] * plane.inv_kx;
            let lat_a = a[1] * INV_M_PER_DEG_LAT;
            let lat_b = b[1] * INV_M_PER_DEG_LAT;
            let (min_lon, max_lon) = (lon_a.min(lon_b), lon_a.max(lon_b));
            let (min_lat, max_lat) = (lat_a.min(lat_b), lat_a.max(lat_b));
            let west = cell(min_lon - CELL_QUERY_EPS_DEG);
            let east = cell(max_lon + CELL_QUERY_EPS_DEG);
            let south = cell(min_lat - CELL_QUERY_EPS_DEG);
            let north = cell(max_lat + CELL_QUERY_EPS_DEG);

            let single_slice = if west == east && south == north {
                let slice = streets.column_slice(longitude_cell(west), south, north, &mut street_cursor);
                if slice.is_empty() {
                    continue;
                }
                Some(slice)
            } else {
                None
            };

            let (ax0, ax1) = (a[0].min(b[0]), a[0].max(b[0]));
            let (ay0, ay1) = (a[1].min(b[1]), a[1].max(b[1]));
            let (rx, ry) = (b[0] - a[0], b[1] - a[1]);
            let r_len2 = rx * rx + ry * ry;
            let ibbox = IntBBox::from_deg(plane.origin_lon, min_lon, max_lon, min_lat, max_lat);
            seg_hits.clear();

            let mut scan_slice = |slice: &[Piece]| {
                for &piece in slice {
                    let epts = g.edge_points(piece.owner as usize);
                    let (p0, p1) = (epts[piece.segment as usize], epts[piece.segment as usize + 1]);
                    if let Some(bb) = ibbox {
                        if !bb.overlaps_seg(p0, p1) {
                            continue;
                        }
                        let dx_i = i64::from(p1[0]) - i64::from(p0[0]);
                        if dx_i.abs() < 1_000_000_000 {
                            let sx_e = dx_i as f64 * kx_1e7;
                            let sy_e = (i64::from(p1[1]) - i64::from(p0[1])) as f64 * KY_1E7;
                            let s_len2 = sx_e * sx_e + sy_e * sy_e;
                            if s_len2 >= INT_PAR_MIN_LEN2 {
                                let d = rx * sy_e - ry * sx_e;
                                if d * d < INT_PAR_SIN2 * r_len2 * s_len2 {
                                    continue;
                                }
                            }
                        }
                    }
                    let (sa, sb) = (plane.at(rounded(p0)), plane.at(rounded(p1)));
                    if sa[0].max(sb[0]) < ax0 - BBOX_EPS_M
                        || sa[0].min(sb[0]) > ax1 + BBOX_EPS_M
                        || sa[1].max(sb[1]) < ay0 - BBOX_EPS_M
                        || sa[1].min(sb[1]) > ay1 + BBOX_EPS_M
                    {
                        continue;
                    }
                    let (sx, sy) = (sb[0] - sa[0], sb[1] - sa[1]);
                    let denom = rx * sy - ry * sx;
                    if denom.abs() < 1e-9 {
                        continue;
                    }
                    let cross2 = denom * denom;
                    let len2_prod = r_len2 * (sx * sx + sy * sy);
                    let angle_ok = if len2_prod.is_normal() {
                        if cross2 < SIN2_MIN_ANGLE_LO * len2_prod {
                            continue;
                        }
                        cross2 > SIN2_MIN_ANGLE_HI * len2_prod
                    } else {
                        false
                    };
                    let (qx, qy) = (sa[0] - a[0], sa[1] - a[1]);
                    let t = (qx * sy - qy * sx) / denom;
                    if !(0.0..=1.0).contains(&t) {
                        continue;
                    }
                    let u = (qx * ry - qy * rx) / denom;
                    if !(0.0..=1.0).contains(&u) {
                        continue;
                    }
                    let seg = Seg {
                        a: sa,
                        b: sb,
                        owner: piece.owner,
                    };
                    if !angle_ok && seg.angle(a, b) < MIN_ANGLE {
                        continue;
                    }
                    let Some((cx, cy)) = cell_m_overlap(a, b, 0.0, sa, sb) else {
                        continue;
                    };
                    if seg_hits.iter().any(|h| h.0.2 == piece.owner && h.0.3 == piece.segment) {
                        continue;
                    }
                    let p = [a[0] + t * rx, a[1] + t * ry];
                    if !self.on_bridge(g, plane, BridgeQuery { p, a, b, rx, ry, r_len2 }, &mut bridge_cursor) {
                        seg_hits.push((
                            (cx, cy, piece.owner, piece.segment),
                            Hit {
                                along: cum[i] + t * length,
                                position: i as f64 + t,
                                index: if t < 0.5 { i } else { i + 1 },
                                p,
                                seg,
                            },
                        ));
                    }
                }
            };

            if let Some(slice) = single_slice {
                scan_slice(slice);
            } else {
                let dlon = lon_b - lon_a;
                let dlat = lat_b - lat_a;
                // For diagonal segments spanning multiple columns and rows, narrow
                // each column's latitude band to the cells the segment actually crosses.
                let clamp_y = west < east && south < north && dlon.abs() > 1e-6;
                let inv_dlon = if clamp_y { 1.0 / dlon } else { 0.0 };
                for x_raw in west..=east {
                    let (col_south, col_north) = if clamp_y {
                        let x_lo = x_raw as f64 * CELL_DEG - CELL_QUERY_EPS_DEG;
                        let x_hi = (x_raw + 1) as f64 * CELL_DEG + CELL_QUERY_EPS_DEG;
                        let (t0, t1) = if dlon > 0.0 {
                            (((x_lo - lon_a) * inv_dlon).clamp(0.0, 1.0), ((x_hi - lon_a) * inv_dlon).clamp(0.0, 1.0))
                        } else {
                            (((x_hi - lon_a) * inv_dlon).clamp(0.0, 1.0), ((x_lo - lon_a) * inv_dlon).clamp(0.0, 1.0))
                        };
                        let l0 = lat_a + t0 * dlat;
                        let l1 = lat_a + t1 * dlat;
                        (
                            cell(l0.min(l1) - CELL_QUERY_EPS_DEG).max(south),
                            cell(l0.max(l1) + CELL_QUERY_EPS_DEG).min(north),
                        )
                    } else {
                        (south, north)
                    };
                    let x = longitude_cell(x_raw);
                    if col_south < 0 && col_north >= 0 {
                        scan_slice(streets.column_slice(x, col_south, -1, &mut street_cursor));
                        scan_slice(streets.column_slice(x, 0, col_north, &mut street_cursor));
                    } else {
                        scan_slice(streets.column_slice(x, col_south, col_north, &mut street_cursor));
                    }
                }
            }

            if seg_hits.len() > 1 {
                // Python visits cells x then y, and pieces in their input order.
                // Keep that order even for coincident hits: sorting hits is stable.
                seg_hits.sort_unstable_by_key(|h| h.0);
            }
            hits.extend(seg_hits.drain(..).map(|h| h.1));
        }
        hits
    }

    fn find(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)], ramps: bool) -> Vec<Crossing> {
        if coords.len() < 2 || self.streets.list.is_empty() {
            return Vec::new();
        }
        let plane = Plane::new(
            (coords.iter().map(|p| p[1]).sum::<f64>() / coords.len() as f64).to_radians().cos(),
            coords[0][0],
        );
        let pts: Vec<_> = coords.iter().map(|&p| plane.at(p)).collect();
        let mut cum = Vec::with_capacity(pts.len());
        let mut acc = 0.0;
        cum.push(0.0);
        for w in pts.windows(2) {
            acc += (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]);
            cum.push(acc);
        }
        let total_len = acc;
        let at = |s: f64| {
            let s = s.clamp(0.0, total_len);
            let (mut lo, mut hi) = (0, cum.len() - 1);
            while lo < hi - 1 {
                let mid = (lo + hi) / 2;
                if cum[mid] <= s {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let span = cum[hi] - cum[lo];
            let f = (s - cum[lo]) / if span == 0.0 { 1.0 } else { span };
            [pts[lo][0] + f * (pts[hi][0] - pts[lo][0]), pts[lo][1] + f * (pts[hi][1] - pts[lo][1])]
        };

        let mut hits = self.collect_hits(g, plane, &pts, &cum);
        let mut clear_cursor = GridCursor::default();
        let mut light_cursor = GridCursor::default();
        let mut stop_cursor = GridCursor::default();

        hits.sort_by(|a, b| a.along.total_cmp(&b.along));
        let same_crossing_m = if ramps { 2.0 } else { SAME_CROSSING_M };
        let mut out = Vec::new();
        let mut start = 0;
        while start < hits.len() {
            let mut end = start + 1;
            let first_owner = hits[start].seg.owner;
            if ramps {
                let first_way = g.edge_way(first_owner as usize);
                while end < hits.len() && hits[end].along - hits[end - 1].along <= same_crossing_m && g.edge_way(hits[end].seg.owner as usize) == first_way {
                    end += 1;
                }
            } else {
                let first_name = name(g, first_owner);
                while end < hits.len() && hits[end].along - hits[end - 1].along <= same_crossing_m && name(g, hits[end].seg.owner) == first_name {
                    end += 1;
                }
            }
            let group = &hits[start..end];
            start = end;
            if !group.iter().any(|h| g.way_level_of(h.seg.owner * 2) == BUSY) {
                continue;
            }
            let (first, last) = (&group[0], &group[group.len() - 1]);
            let (before, after) = (at(first.along - CROSS_M), at(last.along + CROSS_M));
            if first.seg.side(before) == first.seg.side(after) {
                continue;
            }
            let first_way = g.edge_way(first.seg.owner as usize);
            let last_way = if first.seg.owner == last.seg.owner {
                first_way
            } else {
                g.edge_way(last.seg.owner as usize)
            };
            let street = if ramps { "" } else { name(g, first.seg.owner) };
            if !(self.clear_of(
                g,
                plane,
                before,
                ClearTarget {
                    street,
                    owner: first.seg.owner,
                    owner_way: first_way,
                    ramps,
                },
                &mut clear_cursor,
            ) && self.clear_of(
                g,
                plane,
                after,
                ClearTarget {
                    street,
                    owner: last.seg.owner,
                    owner_way: last_way,
                    ramps,
                },
                &mut clear_cursor,
            )) {
                continue;
            }
            let light = group.iter().any(|h| {
                signals.iter().any(|&(a, b)| a < b && h.position >= a - 1e-9 && h.position <= b + 1e-9) || self.light_near(g, plane, h.p, &mut light_cursor)
            });
            let level = if ramps {
                BUSY
            } else {
                group.iter().map(|h| g.way_hot_of(h.seg.owner * 2).level()).max().unwrap_or(BUSY)
            };
            out.push(Crossing {
                index: first.index,
                coord: plane.back(first.p),
                street: if ramps {
                    g.name(g.way_of(first.seg.owner * 2).name).into()
                } else {
                    street.into()
                },
                light,
                stop: if light {
                    None
                } else {
                    self.stop_near(g, plane, group.iter().map(|h| h.p), &mut stop_cursor)
                },
                facts: group_facts(g, group.iter().map(|h| h.seg.owner)),
                level,
                ramp: if ramps { Some(ramp_details(g, first.seg.owner * 2)) } else { None },
            });
        }
        out
    }
}

#[derive(Clone, Copy)]
struct BridgeQuery {
    p: Point,
    a: Point,
    b: Point,
    rx: f64,
    ry: f64,
    r_len2: f64,
}

#[derive(Clone, Copy)]
struct ClearTarget<'a> {
    street: &'a str,
    owner: u32,
    owner_way: u32,
    ramps: bool,
}

#[derive(Clone, Copy)]
struct Plane {
    cos_lat: f64,
    origin_lon: f64,
    kx: f64,
    inv_kx: f64,
}
impl Plane {
    #[inline]
    fn new(cos_lat: f64, origin_lon: f64) -> Self {
        let kx = cos_lat * 111320.0;
        Self {
            cos_lat,
            origin_lon,
            kx,
            inv_kx: 1.0 / kx,
        }
    }
    #[inline]
    fn at(self, p: Point) -> Point {
        let lon = crate::geo::unwrap_longitude(self.origin_lon, p[0]);
        [lon * self.cos_lat * 111320.0, p[1] * 110540.0]
    }
    #[inline]
    fn back(self, p: Point) -> Point {
        [crate::geo::wrap_longitude(p[0] / self.kx), p[1] / 110540.0].map(|x| {
            let r = (x * 1e5).round() / 1e5;
            if r == 0.0 { 0.0 } else { r }
        })
    }
}

struct Hit {
    along: f64,
    position: f64,
    index: usize,
    p: Point,
    seg: Seg,
}
#[derive(Clone, Copy)]
struct Seg {
    a: Point,
    b: Point,
    owner: u32,
}
impl Seg {
    fn angle(&self, a: Point, b: Point) -> f64 {
        let d = ((b[1] - a[1]).atan2(b[0] - a[0]) - (self.b[1] - self.a[1]).atan2(self.b[0] - self.a[0]))
            .to_degrees()
            .abs()
            % 180.0;
        d.min(180.0 - d)
    }
    #[inline]
    fn angle_lt_min(&self, a: Point, b: Point, rx: f64, ry: f64, r_len2: f64) -> bool {
        let (sx, sy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let denom = rx * sy - ry * sx;
        let cross2 = denom * denom;
        let len2_prod = r_len2 * (sx * sx + sy * sy);
        if len2_prod.is_normal() {
            if cross2 < SIN2_MIN_ANGLE_LO * len2_prod {
                return true;
            }
            if cross2 > SIN2_MIN_ANGLE_HI * len2_prod {
                return false;
            }
        }
        self.angle(a, b) < MIN_ANGLE
    }
    #[inline]
    fn side(&self, p: Point) -> bool {
        (self.b[0] - self.a[0]) * (p[1] - self.a[1]) - (self.b[1] - self.a[1]) * (p[0] - self.a[0]) > 0.0
    }
    #[inline]
    fn distance(&self, p: Point) -> f64 {
        let (sx, sy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let length2 = sx * sx + sy * sy;
        let t = (((p[0] - self.a[0]) * sx + (p[1] - self.a[1]) * sy) / if length2 == 0.0 { 1e-12 } else { length2 }).clamp(0.0, 1.0);
        (p[0] - (self.a[0] + t * sx)).hypot(p[1] - (self.a[1] + t * sy))
    }
}

/// Motorways and motorway links at grade, only on graphs carrying car roads.
pub fn ramp_street(g: &Graph, e: usize) -> bool {
    if !g.car_roads {
        return false;
    }
    let de = (e * 2) as u32;
    g.way_rc_of(de) == RoadClass::Motorway && !g.way_has_flag_of(de, W_BRIDGE | W_TUNNEL) && !g.way_has2_of(de, W2_AREA)
}

fn motor_direction(w: &crate::graph::WayInfo) -> Option<bool> {
    use crate::graph::*;
    if !w.has3(W3_CLOSED) || w.has(W_BIKE | W_FOOT) || crate::cost::alleycat_opens_way(w) {
        return None;
    }
    match (w.has3(W3_WRONG_FWD), w.has3(W3_WRONG_BWD)) {
        (false, true) => Some(true),
        (true, false) => Some(false),
        _ => None,
    }
}

/// Follow each end independently. Downstream follows motor traffic;
/// upstream follows it in reverse. Missing direction or mixed terminals
/// can still supply an unambiguous ref, but never an on/off guess.
pub fn ramp_details(g: &Graph, de: u32) -> Ramp {
    let de = de & !1;
    let w = g.way_of(de);
    let direction = motor_direction(&w);
    let mut refs = Vec::new();
    let mut complete = true;
    let mut ends = Vec::new();
    if w.link != 0 {
        for head in [false, true] {
            let upstream = head != direction.unwrap_or(true);
            let mut todo = vec![(if head { g.head(de) } else { g.tail(de) }, 0)];
            let mut seen = vec![de >> 1];
            let (mut motorway, mut surface, mut known) = (false, false, direction.is_some());
            while let Some((v, depth)) = todo.pop() {
                if depth >= 16 || seen.len() >= 128 {
                    complete = false;
                    break;
                }
                let (mut links, mut main) = (false, false);
                for &a in g.out_arcs(v) {
                    if a >> 1 == de >> 1 {
                        continue;
                    }
                    let road = g.way_of(a);
                    if road.rc() != RoadClass::Motorway {
                        continue;
                    }
                    if road.link == 0 {
                        main = true;
                        motorway = true;
                        let r = g.name(road.ref_);
                        if !refs.iter().any(|x| x == r) {
                            refs.push(r.to_string());
                        }
                        continue;
                    }
                    match motor_direction(&road) {
                        Some(forward) if (a & 1 == 0) != (forward != upstream) => continue,
                        None => known = false,
                        _ => {}
                    }
                    links = true;
                    if !seen.contains(&(a >> 1)) {
                        seen.push(a >> 1);
                        todo.push((g.head(a), depth + 1));
                    }
                }
                if !links && !main {
                    surface = true;
                }
            }
            ends.push((motorway, surface, known));
        }
    }
    let ref_ = if !g.name(w.ref_).is_empty() {
        Some(g.name(w.ref_).to_string())
    } else if complete && refs.len() == 1 && !refs[0].is_empty() {
        refs.pop()
    } else {
        None
    };
    let ramp = if complete && ends.len() == 2 && ends.iter().all(|e| e.2) {
        match (ends[0].0, ends[0].1, ends[1].0, ends[1].1) {
            (false, true, true, false) => Some(if direction == Some(true) { "on" } else { "off" }),
            (true, false, false, true) => Some(if direction == Some(true) { "off" } else { "on" }),
            _ => None,
        }
    } else {
        None
    };
    Ramp {
        way: (w.osm_id, g.edge_way((de >> 1) as usize)),
        road: if w.link != 0 { "ramp" } else { "motorway" },
        ref_,
        ramp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{self, W_BIKE, W_FOOT, W3_PRIVATE};
    use crate::kinds::{MODERATE, N_STOP};
    use crate::test_support::Network;

    #[test]
    fn hot_way_ramp_and_grid_predicates_match_way_of_on_v4_and_v5() {
        let mut net = Network::new(&[
            [-900_000_000, 380_000_000],
            [-899_990_000, 380_000_000],
            [-899_980_000, 380_000_000],
            [-899_970_000, 380_000_000],
            [-899_960_000, 380_000_000],
            [-899_950_000, 380_000_000],
            [-899_940_000, 380_000_000],
            [-899_930_000, 380_000_000],
            [-899_920_000, 380_000_000],
        ]);
        // 0: motorway at grade (ramp_street = true)
        {
            let e = net.edge(0, 1);
            e.way.road_class = RoadClass::Motorway as u8;
            e.way.level = BUSY;
            e.way.flags = 0;
        }
        // 1: motorway link at grade (ramp_street = true)
        {
            let e = net.edge(1, 2);
            e.way.road_class = RoadClass::Motorway as u8;
            e.way.link = 1;
            e.way.level = BUSY;
            e.way.flags = 0;
        }
        // 2: motorway bridge (ramp_street = false, ramp bridge = true, ordinary bridge = false when car_roads)
        {
            let e = net.edge(2, 3);
            e.way.road_class = RoadClass::Motorway as u8;
            e.way.level = BUSY;
            e.way.flags = W_BRIDGE;
        }
        // 3: motorway tunnel (ramp_street = false)
        {
            let e = net.edge(3, 4);
            e.way.road_class = RoadClass::Motorway as u8;
            e.way.level = BUSY;
            e.way.flags = W_TUNNEL;
        }
        // 4: motorway area (ramp_street = false)
        {
            let e = net.edge(4, 5);
            e.way.road_class = RoadClass::Motorway as u8;
            e.way.level = BUSY;
            e.way.flags = 0;
            e.way.flags2 = W2_AREA;
        }
        // 5: busy primary street at grade (street = true)
        {
            let e = net.edge(5, 6);
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = BUSY;
            e.way.flags = W_BIKE | W_FOOT;
        }
        // 6: bike+foot bridge on secondary (bridge = true, ramp bridge = true)
        {
            let e = net.edge(6, 7);
            e.way.road_class = RoadClass::Secondary as u8;
            e.way.level = MODERATE;
            e.way.flags = W_BRIDGE | W_BIKE | W_FOOT;
        }
        // 7: private bridge (bridge = true, ramp bridge = true)
        {
            let e = net.edge(7, 8);
            e.way.road_class = RoadClass::Tertiary as u8;
            e.way.level = QUIET;
            e.way.flags = W_BRIDGE;
            e.way.flags3 = W3_PRIVATE;
        }
        net.flags[5] = N_STOP;
        let mut g4_mem = net.build();
        g4_mem.car_roads = true;
        g4_mem.graph_id = graph::compute_graph_id(&g4_mem);

        let dir = std::env::temp_dir().join(format!("sw-crossings-v5-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let v4_path = dir.join("g4.swmap");
        let v5_path = dir.join("g5.swmap");
        graph::save(&g4_mem, &v4_path).unwrap();
        graph::upgrade_v5(&v4_path, &v5_path).unwrap();
        let g4 = graph::load(&v4_path).unwrap();
        let g5 = graph::load(&v5_path).unwrap();
        assert_eq!(g4.format(), 4);
        assert_eq!(g5.format(), 5);

        for g in [&g4, &g5] {
            for e in 0..g.n_edges() {
                let w = g.way_of((e * 2) as u32);
                let ref_ramp_street = g.car_roads && w.rc() == RoadClass::Motorway && !w.has(W_BRIDGE | W_TUNNEL) && !w.has2(W2_AREA);
                let ref_ramp_bridge = w.has(W_BRIDGE);
                let ref_street = matches!(w.rc(), RoadClass::Trunk | RoadClass::Primary | RoadClass::Secondary | RoadClass::Tertiary)
                    && w.level != QUIET
                    && w.link == 0
                    && !w.has2(W2_AREA)
                    && !w.has(W_BRIDGE | W_TUNNEL);
                let ref_bridge = w.has(W_BRIDGE) && (!g.car_roads || w.has(W_BIKE | W_FOOT) || w.has3(W3_PRIVATE));
                assert_eq!(ramp_street(g, e), ref_ramp_street, "ramp_street edge {e}");
                assert_eq!(g.way_has_flag_of((e * 2) as u32, W_BRIDGE), ref_ramp_bridge, "ramp_bridge edge {e}");
                assert_eq!(street(g, e), ref_street, "street edge {e}");
                assert_eq!(bridge(g, e), ref_bridge, "bridge edge {e}");
            }
        }

        let idx4 = Index::new(&g4);
        idx4.prepare_ramps(&g4);
        let idx5 = Index::new(&g5);
        idx5.prepare_ramps(&g5);
        assert_eq!(idx4.lists(), idx5.lists());
        assert_eq!(idx4.stops(), idx5.stops());
        let r4 = idx4.ramps.get().unwrap();
        let r5 = idx5.ramps.get().unwrap();
        assert_eq!(r4.lists(), r5.lists());
        assert!(!r5.streets.list.is_empty());
        assert!(!r5.bridges.list.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_helpers_match_partition_point_across_sizes_and_hints() {
        for len in (0..=64).chain([127, 128, 129, 1023, 1024, 1025]) {
            let list: Vec<Piece> = (0..len)
                .map(|i| Piece {
                    // Include runs of duplicate keys and gaps.
                    key: ((i / 3) as u64) * 5 + 10,
                    owner: i as u32,
                    segment: 0,
                })
                .collect();
            let mut targets = vec![0u64, 9, 10, 11, 14, 15, 16, u64::MAX];
            if let Some(last) = list.last() {
                targets.push(last.key - 1);
                targets.push(last.key);
                targets.push(last.key + 1);
            }
            if len > 4 {
                targets.push(list[len / 2].key);
                targets.push(list[len / 2].key + 1);
            }
            let hints = [0, 1, len / 4, len / 2, len.saturating_sub(1), len, len + 10];
            for &target in &targets {
                let exp_lo = list.partition_point(|p| p.key < target);
                let exp_hi = list.partition_point(|p| p.key <= target);
                assert_eq!(branchless_lower_bound(&list, target), exp_lo, "len={len} target={target}");
                assert_eq!(branchless_upper_bound(&list, target), exp_hi, "len={len} target={target}");
                for &hint in &hints {
                    assert_eq!(lower_bound_hint(&list, hint, target), exp_lo, "len={len} hint={hint} target={target}");
                    let exp_from = hint.min(len) + list[hint.min(len)..].partition_point(|p| p.key <= target);
                    assert_eq!(
                        upper_bound_gallop(&list, hint.min(len), target),
                        exp_from,
                        "upper_bound_gallop len={len} from={} target={target}",
                        hint.min(len)
                    );
                }
            }
        }
    }

    #[test]
    fn column_buckets_and_cursor_match_partition_point_across_hemispheres_and_gaps() {
        let check_grid = |mut list: Vec<Piece>, queries: &[(i32, i32, i32)]| {
            list.sort_unstable();
            let grid = Grid::from_list(Cow::Owned(list));
            let view = grid.view();
            let mut cursor = GridCursor::default();
            for &(x, s, n) in queries {
                let exp_from = grid.list.partition_point(|p| p.key < key(x, s));
                let exp_to = exp_from + grid.list[exp_from..].partition_point(|p| p.key <= key(x, n));
                let actual = view.column_slice(x, s, n, &mut cursor);
                assert_eq!(actual, &grid.list[exp_from..exp_to], "query x={x} s={s} n={n}");
            }
        };

        // 1. Negative-only columns (western hemisphere) with interior gaps.
        let mut neg = Vec::new();
        for x in (-90600..-90000).step_by(2) {
            for y in [38500, 38501, 38505, 38510] {
                neg.push(Piece {
                    key: key(x, y),
                    owner: (x + 100_000) as u32,
                    segment: y as u32,
                });
            }
        }
        assert!(neg.len() >= BUCKET_MIN_LEN);
        check_grid(
            neg,
            &[
                // Sentinel value against fresh default cursor.
                (i32::MIN, 0, 10),
                // Out-of-bounds west and east, repeated with changing s and n (exercises empty sentinel).
                (-91000, 38500, 38500),
                (-91000, 38500, 38510),
                (-91000, 38505, 38515),
                (-89000, 38500, 38500),
                (-89000, 38500, 38510),
                (-89000, 38501, 38520),
                // Positive x against negative-only grid.
                (100, 0, 10),
                (100, 0, 20),
                // Empty interior gap column repeated with expanding n.
                (-90499, 38500, 38500),
                (-90499, 38500, 38510),
                (-90499, 38499, 38511),
                // Populated column with cache hit, empty sub-range, same s expanding n, shifted s.
                (-90500, 38500, 38501),
                (-90500, 38500, 38501),
                (-90500, 38502, 38504),
                (-90500, 38503, 38503),
                (-90500, 38500, 38510),
                (-90500, 38505, 38510),
                (-90002, 38500, 38510),
            ],
        );

        // 2. Prime-meridian + equator straddling + wide span forcing shift > 0.
        let mut mixed = Vec::new();
        for x in (-12000..=12000).step_by(12) {
            for y in [-5, -1, 0, 1, 5] {
                mixed.push(Piece {
                    key: key(x, y),
                    owner: (x + 20_000) as u32,
                    segment: (y + 10) as u32,
                });
            }
        }
        assert!(mixed.len() >= BUCKET_MIN_LEN);
        check_grid(
            mixed,
            &[
                (-15000, -10, -1),
                (-15000, 0, 10),
                (-12000, -5, -1),
                (-12000, 0, 5),
                (-12, -5, -1),
                (-12, 0, 5),
                (-1, -5, -1),
                (-1, 0, 5),
                (0, -5, -1),
                (0, 0, 5),
                (12, -5, -1),
                (12, 0, 5),
                (12000, -5, -1),
                (12000, 0, 5),
                (15000, -5, -1),
                (15000, 0, 5),
                (15000, 0, 20),
            ],
        );
    }

    #[test]
    fn diagonal_multi_cell_segments_and_angle_boundaries_match_rules() {
        // Place a vertical busy street at lon = -90.25000 spanning several cells,
        // crossed by a long multi-cell diagonal route and near-25-degree routes.
        let origin = [-90.25_f64, 38.6_f64];
        let kx = origin[1].to_radians().cos() * 111320.0;
        let pt_i32 = |x_m: f64, y_m: f64| -> [i32; 2] {
            [
                ((origin[0] + x_m / kx) * 1e7).round() as i32,
                ((origin[1] + y_m / 110540.0) * 1e7).round() as i32,
            ]
        };
        let pt_deg = |x_m: f64, y_m: f64| -> Point { [origin[0] + x_m / kx, origin[1] + y_m / 110540.0] };
        let mut net = Network::new(&[pt_i32(0.0, -600.0), pt_i32(0.0, 600.0), pt_i32(0.0, -5.0), pt_i32(0.0, 5.0)]);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = BUSY;
        }
        let mut g = net.build();
        g.str_offsets = &[0, 0, 4];
        g.str_bytes = b"Main";
        let index = Index::new(&g);

        // Long diagonal spanning > 10 x 10 grid cells (~1 km each way).
        let diag = [pt_deg(-500.0, -500.0), pt_deg(500.0, 500.0)];
        let hits = index.crossings(&g, &diag);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].street, "Main");

        // Reversed diagonal (dlon < 0).
        let rev = [pt_deg(500.0, -500.0), pt_deg(-500.0, 500.0)];
        let rev_hits = index.crossings(&g, &rev);
        assert_eq!(rev_hits.len(), 1);

        // Tight angle boundary around MIN_ANGLE (25 degrees), including inside
        // the [24.999, 25.001] fallback band.
        for (deg, expected) in [(24.5_f64, 0), (24.9995, 0), (25.0005, 1), (25.5, 1)] {
            let (dx, dy) = (300.0 * deg.to_radians().sin(), 300.0 * deg.to_radians().cos());
            let line = [pt_deg(-dx, -dy), pt_deg(dx, dy)];
            assert_eq!(index.crossings(&g, &line).len(), expected, "angle {deg}");
        }
    }

    #[test]
    fn antimeridian_wrapping_street_crossed_below_179_deg_is_detected() {
        // A busy street whose short arc crosses +/-180 (178.90 -> -179.95)
        // crossed perpendicularly at 178.95, where `IntBBox::from_deg` is active
        // (`< 179.0`). `IntBBox::overlaps_seg` must not reject the wrapping edge.
        let mut net = Network::new(&[[1_789_000_000, 0], [-1_799_500_000, 0]]);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = BUSY;
        }
        let mut g = net.build();
        g.str_offsets = &[0, 0, 4];
        g.str_bytes = b"Seam";
        let index = Index::new(&g);
        let hits = index.crossings(&g, &[[178.95, -0.001], [178.95, 0.001]]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].street, "Seam");
        assert!((hits[0].coord[0] - 178.95).abs() < 1e-5);
        assert_eq!(hits[0].coord[1], 0.0);
    }

    #[test]
    fn route_far_from_origin_lon_detects_crossings_accurately() {
        // Route starts at -90.0 deg and crosses a busy north-south street at
        // +10.0 deg (`|lon - origin_lon| = 100 deg > 79 deg`, disabling `IntBBox`).
        let mut net = Network::new(&[[100_000_000, -10_000], [100_000_000, 10_000]]);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = BUSY;
        }
        let mut g = net.build();
        g.str_offsets = &[0, 0, 3];
        g.str_bytes = b"Far";
        let index = Index::new(&g);
        let local = index.crossings(&g, &[[9.999, 0.0], [10.001, 0.0]]);
        let far_origin = index.crossings(&g, &[[-90.0, 0.0], [9.999, 0.0], [10.001, 0.0]]);
        assert_eq!(local.len(), 1);
        assert_eq!(far_origin.len(), 1);
        assert_eq!(far_origin[0].street, local[0].street);
        assert_eq!(far_origin[0].coord, local[0].coord);
        assert_eq!(far_origin[0].facts, local[0].facts);
    }
}
