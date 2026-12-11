//! Busy crossings in the answer, by a client's crossings.py geometry rules.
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
const SAME_CROSSING_M: f64 = 60.0;
const LIGHT_M: f64 = 25.0;
/// A stop that halts the busy street's traffic this close controls a
/// crossing too (#37), but a stop sign on the busy street nearer than
/// STOP_OWN_M is the junction's own and doesn't say whose traffic stops.
const STOP_M: f64 = 25.0;
const STOP_OWN_M: f64 = 3.0;
const ON_BRIDGE_M: f64 = 4.0;
const CELL_M: f64 = 60.0;
/// The permanent grid only finds candidates; the route's plane decides the tests.
/// Changing it changes the grids maps store: bump GRIDS.
const CELL_DEG: f64 = 0.001;

/// The grids a map stores and the rules baked into them (`street`,
/// `CELL_DEG`, `rounded`, `key`, `stop_grid`), recorded in its meta as
/// `crossing_grids`. 2: maps store the stop grid too (`cross_stops`, #39).
/// 3: marked car-road maps exclude bridges no rider can use.
/// On a change to the rules, bump GRIDS and set GRIDS_MIN to it, so older
/// maps are scanned at start-up instead of trusted; on adding a grid, bump
/// GRIDS only, so older maps still lend the grids they have.
/// Wrapping longitude cells at the date line (#77) changed no label: older
/// grids differ only within a cell of ±180°, and are replaced at the weekly
/// rebuild. A label would rescan every map at start-up (Europe's lines are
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
    /// Unlit, but the busy street's traffic stops (#37): "all" at an all-way
    /// stop, "approach" where a stop sign on the busy street stops it one way.
    pub stop: Option<&'static str>,
    /// Left out of this form (the bench compares it to crossings.py's); the
    /// server's answer carries it.
    #[serde(skip)]
    pub facts: Facts,
    #[serde(flatten)]
    pub ramp: Option<Ramp>,
}

/// The crossed street's facts (a client #150), for the rider's own bar on
/// which unlit crossings to warn about. Straight from the map's way facts.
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
/// `lanes_both_ways()` reads from the `oneway` tag. Where the map has car facts
/// for the way, they say: cars may go only one way along it, whatever bikes may
/// do (a contraflow bike lane doesn't matter). A roundabout is the exception:
/// cars go one way round it tagged or not, and a client counts only a tagged
/// `oneway`. Without car facts, or a record for the way, it's inferred from what
/// the map does keep (`oneway_inferred`).
fn tagged_oneway(g: &Graph, de: u32) -> bool {
    let w = g.way_of(de);
    match crate::car::way(g, de) {
        Some(c) if !w.has(W_ROUNDABOUT) => (c.fwd == 0) != (c.bwd == 0),
        _ => oneway_inferred(&w),
    }
}

/// The map without car facts doesn't keep `oneway`. The stored traffic level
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
fn group_facts(g: &Graph, hits: &[u32]) -> Facts {
    hits.iter()
        .map(|&e| (g.way_of(e * 2).rc() as u8, way_facts(g, e * 2)))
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

/// A street crossings count: trunk to tertiary, as crossings.py's tiles hold
/// them (no `_link` slip lanes or ramps), moderate or busy, not an area.
/// Maps store the grids this picks: bump GRIDS when it changes.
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
/// Unmarked maps retain the original selection, including closed bridges.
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

/// The same inputs as the startup index, in crossings.py's tile format.
/// A stretch has its own ID: reusing an OSM way ID loses all but its first
/// stretch when Python removes duplicate ways from neighbouring tiles.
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
        Self { list: Cow::Owned(list) }
    }

    /// The segments near a to b, in the order Python's grid visits them, in
    /// `near`'s buffers (kept for the next query).
    #[allow(clippy::too_many_arguments)]
    fn near<'n>(&self, g: &Graph, plane: Plane, a: Point, b: Point, pad: f64, lights: bool, near: &'n mut Near) -> impl Iterator<Item = &'n Seg> {
        let lo = [
            (a[0].min(b[0]) - pad).div_euclid(CELL_M) as i32,
            (a[1].min(b[1]) - pad).div_euclid(CELL_M) as i32,
        ];
        let hi = [
            (a[0].max(b[0]) + pad).div_euclid(CELL_M) as i32,
            (a[1].max(b[1]) + pad).div_euclid(CELL_M) as i32,
        ];
        // Include the whole Python cell, including pieces outside the query's box.
        let west = cell(lo[0] as f64 * CELL_M / (plane.0 * 111320.0) - 1e-9);
        let east = cell((hi[0] + 1) as f64 * CELL_M / (plane.0 * 111320.0) + 1e-9);
        let south = cell(lo[1] as f64 * CELL_M / 110540.0 - 1e-9);
        let north = cell((hi[1] + 1) as f64 * CELL_M / 110540.0 + 1e-9);
        let Near { pieces, segs } = near;
        pieces.clear();
        segs.clear();
        // Unsigned cell keys wrap at the equator.
        let (ranges, count) = if south < 0 && north >= 0 {
            ([(south, -1), (0, north)], 2)
        } else {
            ([(south, north), (0, 0)], 1)
        };
        for x in west..=east {
            let x = longitude_cell(x);
            for &(s, n) in &ranges[..count] {
                let from = self.list.partition_point(|p| p.key < key(x, s));
                let to = from + self.list[from..].partition_point(|p| p.key <= key(x, n));
                pieces.extend(self.list[from..to].iter().map(|p| (p.owner, p.segment)));
            }
        }
        pieces.sort_unstable();
        pieces.dedup();
        for &(owner, i) in pieces.iter() {
            let (a, b) = if lights {
                let p = plane.at(rounded(g.node_coord[owner as usize]));
                (p, p)
            } else {
                let pts = g.edge_points(owner as usize);
                (plane.at(rounded(pts[i as usize])), plane.at(rounded(pts[i as usize + 1])))
            };
            let x = lo[0].max((a[0].min(b[0]) / CELL_M).floor() as i32);
            let y = lo[1].max((a[1].min(b[1]) / CELL_M).floor() as i32);
            if x <= hi[0].min((a[0].max(b[0]) / CELL_M).floor() as i32) && y <= hi[1].min((a[1].max(b[1]) / CELL_M).floor() as i32) {
                segs.push(((x, y, owner, i), Seg { a, b, owner }));
            }
        }
        // Python visits cells x then y, and pieces in their input order.
        // Keep that order even for coincident hits: sorting hits is stable.
        segs.sort_unstable_by_key(|s| s.0);
        segs.iter().map(|s| &s.1)
    }
}

/// `Grid::near`'s working buffers, reused query to query.
#[derive(Default)]
struct Near {
    pieces: Vec<(u32, u32)>,
    segs: Vec<((i32, i32, u32, u32), Seg)>,
}

#[derive(Default)]
pub struct Index {
    streets: Grid,
    bridges: Grid,
    lights: Grid,
    /// Stop signs that can halt a busy street's traffic (#37), from node
    /// flags at load: not one of the grids a map stores.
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
    Grid { list: Cow::Owned(list) }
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
        let lights = Grid { list: Cow::Owned(list) };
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
    /// built, empty grid must not trigger a whole-map scan.
    ///
    /// A map from GRIDS_MIN on lends what it has: grids 2 only added the stop
    /// grid (#39), so a map built under 1 lends its other three and has its
    /// stops scanned.
    pub fn from_graph(g: &Graph) -> Self {
        let version = g.meta()["crossing_grids"].as_u64().unwrap_or(0);
        if !(u64::from(GRIDS_MIN)..=u64::from(GRIDS)).contains(&version) {
            return Self::new(g);
        }
        Self {
            streets: Grid {
                list: Cow::Borrowed(g.cross_streets),
            },
            bridges: Grid {
                list: Cow::Borrowed(g.cross_bridges),
            },
            lights: Grid {
                list: Cow::Borrowed(g.cross_lights),
            },
            ramps: OnceLock::new(),
            stops: if version >= 2 {
                Grid {
                    list: Cow::Borrowed(g.cross_stops),
                }
            } else {
                stop_grid(g)
            },
        }
    }

    /// What stops the busy traffic near these points (in the plane), if
    /// anything (#37): "all" wins over "approach".
    fn stop_near(&self, g: &Graph, plane: Plane, points: &[Point], near: &mut Near) -> Option<&'static str> {
        let mut found = None;
        for &p in points {
            for s in self.stops.near(g, plane, p, p, STOP_M, true, near) {
                let d = (s.a[0] - p[0]).hypot(s.a[1] - p[1]);
                if d <= STOP_M && g.node_flags[s.owner as usize] & u32::from(N_STOP_ALL) != 0 {
                    return Some("all");
                }
                if (STOP_OWN_M..=STOP_M).contains(&d) && g.node_flags[s.owner as usize] & u32::from(N_STOP_ALL) == 0 {
                    found = Some("approach");
                }
            }
        }
        found
    }

    /// The same at a junction, for a turn across busy traffic.
    pub fn stop_at(&self, g: &Graph, v: u32) -> Option<&'static str> {
        let p = rounded(g.node_coord[v as usize]);
        let plane = Plane(p[1].to_radians().cos(), p[0]);
        self.stop_near(g, plane, &[plane.at(p)], &mut Near::default())
    }

    pub fn lists(&self) -> [&[Piece]; 3] {
        [&self.streets.list, &self.bridges.list, &self.lights.list]
    }

    /// The stop grid (#37), for the build to store as `cross_stops` (#39).
    pub fn stops(&self) -> &[Piece] {
        &self.stops.list
    }

    /// Retained heap bytes, excluding the graph's existing mapped arrays.
    /// The stop grid (#37) is counted apart, in stop_bytes: a map built under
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
    /// maps already store the way flags.
    pub fn crossings_on(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)]) -> Vec<Crossing> {
        self.find(g, coords, signals, false)
    }

    /// Prepare only the additional grids; stored streets, bridges, lights
    /// and stops remain borrowed. Servers do this before accepting requests.
    pub fn prepare_ramps(&self, g: &Graph) {
        if !g.car_roads {
            return;
        }
        self.ramps.get_or_init(|| {
            Box::new(Index {
                streets: Grid::new(g, |e| ramp_street(g, e)),
                // The ramp ruler excludes every highway bridge, including car decks.
                bridges: Grid::new(g, |e| g.way_has_flag_of((e * 2) as u32, W_BRIDGE)),
                lights: Grid {
                    list: self.lights.list.clone(),
                },
                stops: Grid { list: self.stops.list.clone() },
                ..Index::default()
            })
        });
    }

    /// Additional ruler hits only, using the ordinary geometry rules.
    pub fn ramp_crossings(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)]) -> Vec<Crossing> {
        if !g.car_roads {
            return Vec::new();
        }
        self.prepare_ramps(g);
        self.ramps.get().unwrap().find(g, coords, signals, true)
    }

    pub fn ramp_grid_stats(&self) -> (usize, usize) {
        self.ramps.get().map_or((0, 0), |i| (i.streets.list.len() + i.bridges.list.len(), i.bytes()))
    }

    fn find(&self, g: &Graph, coords: &[Point], signals: &[(f64, f64)], ramps: bool) -> Vec<Crossing> {
        let name = |g: &Graph, e: u32| -> String { if ramps { ramp_group(g, e) } else { crate::crossings::name(g, e).into() } };
        if coords.len() < 2 || self.streets.list.is_empty() {
            return Vec::new();
        }
        let plane = Plane(
            (coords.iter().map(|p| p[1]).sum::<f64>() / coords.len() as f64).to_radians().cos(),
            coords[0][0],
        );
        let pts: Vec<_> = coords.iter().map(|&p| plane.at(p)).collect();
        let mut cum = vec![0.0];
        for w in pts.windows(2) {
            cum.push(cum.last().unwrap() + (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]));
        }
        let at = |s: f64| {
            let s = s.clamp(0.0, *cum.last().unwrap());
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
        // One set of buffers for the line's segments, one for the queries
        // made about each hit.
        let (mut outer, mut inner) = (Near::default(), Near::default());
        let clear_of = |p, street: &str, owner, near: &mut Near| {
            !self
                .streets
                .near(g, plane, p, p, CLEAR_M, false, near)
                .any(|s| (s.owner == owner || (!street.is_empty() && name(g, s.owner) == street)) && s.distance(p) < CLEAR_M)
        };
        let mut hits = Vec::new();
        for (i, w) in pts.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            let length = cum[i + 1] - cum[i];
            if length <= 0.0 {
                continue;
            }
            for seg in self.streets.near(g, plane, a, b, 0.0, false, &mut outer) {
                let Some(t) = seg.intersect(a, b) else {
                    continue;
                };
                if seg.angle(a, b) < MIN_ANGLE {
                    continue;
                }
                let p = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
                let on_bridge = self
                    .bridges
                    .near(g, plane, p, p, ON_BRIDGE_M, false, &mut inner)
                    .any(|s| s.distance(p) <= ON_BRIDGE_M && s.angle(a, b) < MIN_ANGLE);
                if !on_bridge {
                    hits.push(Hit {
                        along: cum[i] + t * length,
                        position: i as f64 + t,
                        index: if t < 0.5 { i } else { i + 1 },
                        p,
                        seg: *seg,
                    });
                }
            }
        }
        hits.sort_by(|a, b| a.along.total_cmp(&b.along));
        let mut out = Vec::new();
        let mut start = 0;
        while start < hits.len() {
            let mut end = start + 1;
            while end < hits.len()
                && name(g, hits[end - 1].seg.owner) == name(g, hits[end].seg.owner)
                && hits[end].along - hits[end - 1].along <= if ramps { 2.0 } else { SAME_CROSSING_M }
            {
                end += 1;
            }
            let group = &hits[start..end];
            start = end;
            let (first, last) = (&group[0], &group[group.len() - 1]);
            let street = name(g, first.seg.owner);
            let (before, after) = (at(first.along - CROSS_M), at(last.along + CROSS_M));
            if !(clear_of(before, &street, first.seg.owner, &mut inner) && clear_of(after, &street, last.seg.owner, &mut inner)) {
                continue;
            }
            if first.seg.side(before) == first.seg.side(after) {
                continue;
            }
            if !group.iter().any(|h| g.way_of(h.seg.owner * 2).level == BUSY) {
                continue;
            }
            let light = group.iter().any(|h| {
                signals.iter().any(|&(a, b)| a < b && h.position >= a - 1e-9 && h.position <= b + 1e-9)
                    || self
                        .lights
                        .near(g, plane, h.p, h.p, LIGHT_M, true, &mut inner)
                        .any(|s| (s.a[0] - h.p[0]).hypot(s.a[1] - h.p[1]) <= LIGHT_M)
            });
            let points: Vec<Point> = group.iter().map(|h| h.p).collect();
            out.push(Crossing {
                index: first.index,
                coord: plane.back(first.p),
                street: if ramps { g.name(g.way_of(first.seg.owner * 2).name).into() } else { street },
                light,
                stop: if light { None } else { self.stop_near(g, plane, &points, &mut inner) },
                facts: group_facts(g, &group.iter().map(|h| h.seg.owner).collect::<Vec<_>>()),
                ramp: if ramps { Some(ramp_details(g, first.seg.owner * 2)) } else { None },
            });
        }
        out
    }
}

#[derive(Clone, Copy)]
struct Plane(f64, f64);
impl Plane {
    fn at(self, p: Point) -> Point {
        let lon = crate::geo::unwrap_longitude(self.1, p[0]);
        [lon * self.0 * 111320.0, p[1] * 110540.0]
    }
    fn back(self, p: Point) -> Point {
        [crate::geo::wrap_longitude(p[0] / (self.0 * 111320.0)), p[1] / 110540.0].map(|x| {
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
    fn intersect(&self, a: Point, b: Point) -> Option<f64> {
        let (rx, ry) = (b[0] - a[0], b[1] - a[1]);
        let (sx, sy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let denom = rx * sy - ry * sx;
        if denom.abs() < 1e-9 {
            return None;
        }
        let (qx, qy) = (self.a[0] - a[0], self.a[1] - a[1]);
        let t = (qx * sy - qy * sx) / denom;
        let u = (qx * ry - qy * rx) / denom;
        ((0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u)).then_some(t)
    }
    fn angle(&self, a: Point, b: Point) -> f64 {
        let d = ((b[1] - a[1]).atan2(b[0] - a[0]) - (self.b[1] - self.a[1]).atan2(self.b[0] - self.a[0]))
            .to_degrees()
            .abs()
            % 180.0;
        d.min(180.0 - d)
    }
    fn side(&self, p: Point) -> bool {
        (self.b[0] - self.a[0]) * (p[1] - self.a[1]) - (self.b[1] - self.a[1]) * (p[0] - self.a[0]) > 0.0
    }
    fn distance(&self, p: Point) -> f64 {
        let (sx, sy) = (self.b[0] - self.a[0], self.b[1] - self.a[1]);
        let length2 = sx * sx + sy * sy;
        let t = (((p[0] - self.a[0]) * sx + (p[1] - self.a[1]) * sy) / if length2 == 0.0 { 1e-12 } else { length2 }).clamp(0.0, 1.0);
        (p[0] - (self.a[0] + t * sx)).hypot(p[1] - (self.a[1] + t * sy))
    }
}

/// Motorways and motorway links at grade, only on maps carrying car roads.
pub fn ramp_street(g: &Graph, e: usize) -> bool {
    if !g.car_roads {
        return false;
    }
    let de = (e * 2) as u32;
    g.way_rc_of(de) == RoadClass::Motorway && !g.way_has_flag_of(de, W_BRIDGE | W_TUNNEL) && !g.way_has2_of(de, W2_AREA)
}

fn ramp_group(g: &Graph, e: u32) -> String {
    // Names and inherited refs describe a ramp; they do not identify it.
    format!("way:{}", g.edge_way(e as usize))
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
}
