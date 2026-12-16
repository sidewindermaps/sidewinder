//! Where the timetable meets the graph: each stop linked for walking and riding
//! to the nearest usable stretch on the graph's main network; through its
//! station's entrances where that's poor; footpaths between stops walked on
//! the graph; and change times from the feeds' rules.

use crate::bikes;
use crate::tt::{LinkRec, NONE, Tables};
use anyhow::Result;
use rayon::prelude::*;
use serde_json::{Value, json};
use sidewinder_core::cost::{self, Metric, Params};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::RoadClass;
use sidewinder_core::search::{Snap, Tree};
use sidewinder_core::snap::{self, Snapper};
use std::collections::HashMap;

/// Walking pace for the footpaths and the walks inside stations: Sidewinder's
/// nominal 5 km/h.
pub const WALK_MPS: f64 = 5.0 / 3.6;
/// A footpath is at most this long, at the nominal pace (the design's 10 minutes).
pub const FOOT_MAX_S: f32 = 600.0;
/// A stop links to a stretch this close; farther only through its station's
/// entrances, or up to `FAR_M` with the straight line counted at 1.5.
pub const NEAR_M: f64 = 100.0;
pub const FAR_M: f64 = 400.0;
/// Changing between two stops takes at least a minute; between two stops of a
/// rail station, two.
pub const MIN_CHANGE_S: u32 = 60;
pub const RAIL_CHANGE_S: u32 = 120;

#[derive(Clone, Copy)]
struct Entrance {
    own_feed: Option<u16>,
    at: [f64; 2],
}

/// The graph stamp a timetable's links are made against: its canonical `graph_id`,
/// build time and counts. A timetable is served only on the graph it was linked to.
pub fn stamp(g: &Graph) -> Value {
    let meta = g.meta();
    let id = g.graph_id_hex();
    json!({
        "graph_id": id,
        "builtAtUnix": meta["built_at_unix"],
        "source": meta["source"],
        "junctions": g.n_nodes(),
        "stretches": g.n_edges(),
        "hash": id,
    })
}

/// The models stops are linked and footpaths walked with.
pub fn foot_params() -> Params {
    let mut p = Params::for_request("foot", "direct", false, false, "any", false, false).expect("the foot model");
    p.sides = false;
    p
}

pub fn bike_params() -> Params {
    Params::for_request("bike", "calm", false, false, "any", false, false).expect("the bike model")
}

/// Stretches on the graph's main network for a profile: in a connected piece
/// of at least a hundredth of the largest (or 20,000 stretches). A platform
/// or concourse mapped as its own island, however big, isn't.
pub fn main_network(g: &Graph, usable: fn(&Graph, u32) -> bool) -> Vec<bool> {
    let n = g.n_nodes();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(p: &mut [u32], mut x: u32) -> u32 {
        while p[x as usize] != x {
            p[x as usize] = p[p[x as usize] as usize];
            x = p[x as usize];
        }
        x
    }
    let ok: Vec<bool> = (0..g.n_edges() as u32)
        .into_par_iter()
        .map(|e| usable(g, e * 2) || usable(g, e * 2 + 1))
        .collect();
    for (e, &usable) in ok.iter().enumerate() {
        if usable {
            let (a, b) = (find(&mut parent, g.edge_from(e)), find(&mut parent, g.edge_to(e)));
            if a != b {
                parent[a as usize] = b;
            }
        }
    }
    let mut size: HashMap<u32, usize> = HashMap::new();
    let roots: Vec<u32> = (0..g.n_edges())
        .map(|e| {
            if ok[e] {
                let r = find(&mut parent, g.edge_from(e));
                *size.entry(r).or_default() += 1;
                r
            } else {
                NONE
            }
        })
        .collect();
    let largest = size.values().copied().max().unwrap_or(0);
    roots.iter().map(|&r| r != NONE && (size[&r] * 100 >= largest || size[&r] >= 20_000)).collect()
}

fn linkable(g: &Graph, m: &Metric, e: u32) -> bool {
    if !(m.usable(e * 2) || m.usable(e * 2 + 1)) {
        return false;
    }
    let wi = g.way_of(e * 2);
    !matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk) && !wi.has(graph::W_TUNNEL) && !wi.has(graph::W_FERRY)
}

/// The nearest linkable stretch within `radius`: (edge, segment, share, metres).
fn nearest(g: &Graph, snapper: &Snapper, m: &Metric, main: &[bool], p: [f64; 2], radius: f64) -> Option<(u32, u32, f64, f64)> {
    snapper
        .near(g, m, p, radius)
        .into_iter()
        .find(|c| main[c.edge as usize] && linkable(g, m, c.edge))
        .map(|c| (c.edge, c.seg, c.t, f64::from(c.dist_m)))
}

fn link_one(g: &Graph, snapper: &Snapper, m: &Metric, main: &[bool], p: [f64; 2], entrances: &[[f64; 2]]) -> (LinkRec, u8) {
    let rec = |(e, seg, t, d): (u32, u32, f64, f64), extra: f64| LinkRec {
        edge: e,
        seg,
        t: t as f32,
        extra: extra.round().min(f64::from(u16::MAX)) as u16,
        dist: d.round().min(f64::from(u16::MAX)) as u16,
    };
    if let Some(c) = nearest(g, snapper, m, main, p, NEAR_M) {
        return (rec(c, c.3 / WALK_MPS), 0);
    }
    // Through the station's nearest entrance that meets the street: the walk
    // inside is the straight line times 1.5, a minute at least.
    let mut best: Option<((u32, u32, f64, f64), f64)> = None;
    for &en in entrances {
        if let Some(c) = nearest(g, snapper, m, main, en, NEAR_M) {
            let inside = (graph::haversine(en, p) * 1.5 / WALK_MPS).max(60.0);
            let total = c.3 / WALK_MPS + inside;
            if best.is_none_or(|b| total < b.1) {
                best = Some((c, total));
            }
        }
    }
    if let Some((c, extra)) = best {
        return (rec(c, extra), 1);
    }
    if let Some(c) = nearest(g, snapper, m, main, p, FAR_M) {
        return (rec(c, c.3 * 1.5 / WALK_MPS), 2);
    }
    (LinkRec::default(), 3)
}

/// Only the nearest usable stretch qualifies: do not hunt for an island
/// beyond a nearer main-network street. Never use this link for footpaths.
fn local_link(g: &Graph, snapper: &Snapper, m: &Metric, main: &[bool], p: [f64; 2]) -> LinkRec {
    snapper
        .near(g, m, p, NEAR_M)
        .into_iter()
        .find(|c| linkable(g, m, c.edge))
        .filter(|c| !main[c.edge as usize])
        .map(|c| LinkRec {
            edge: c.edge,
            seg: c.seg,
            t: c.t as f32,
            extra: (f64::from(c.dist_m) / WALK_MPS).round() as u16,
            dist: c.dist_m.round() as u16,
        })
        .unwrap_or_default()
}

pub fn snap_of(g: &Graph, l: &LinkRec) -> Snap {
    snap::snap_at(g, l.edge, l.seg, f64::from(l.t), f64::from(l.dist))
}

struct LinkCtx<'a> {
    g: &'a Graph,
    snapper: Snapper,
    foot: Metric<'a>,
    bike: Metric<'a>,
    main_foot: Vec<bool>,
    main_bike: Vec<bool>,
}

impl<'a> LinkCtx<'a> {
    fn new(g: &'a Graph) -> Self {
        Self {
            g,
            snapper: Snapper::new(g),
            foot: Metric::new(g, foot_params()),
            bike: Metric::new(g, bike_params()),
            main_foot: main_network(g, cost::foot_usable),
            main_bike: main_network(g, cost::bike_usable),
        }
    }
}

struct FootpathCtx<'a> {
    tables: &'a Tables,
    link: &'a LinkCtx<'a>,
    coords: &'a [[f64; 2]],
    rail: &'a [bool],
    stop_rules: &'a crate::build::StopRules,
    grid: HashMap<(i32, i32), Vec<u32>>,
}

const FOOTPATH_CELL_DEG: f64 = 0.01;

/// A station's entrances (GTFS location_type 2): assigned to the station of the
/// stop nearest them. Held-back (or old, unmarked) feeds may supply entrances
/// only to their own stops, even when another feed shares the station.
fn collect_station_entrances(tables: &Tables, coords: &[[f64; 2]], entrances: &HashMap<String, Vec<[f64; 2]>>) -> Vec<Vec<Entrance>> {
    let n = tables.stops.len();
    let mut station_entrances: Vec<Vec<Entrance>> = vec![Vec::new(); tables.stations.len()];
    for (parent, pts) in entrances {
        let Some((feed_id, _)) = parent.split_once('/') else { continue };
        let Some((fi, feed)) = tables.meta["feeds"]
            .as_array()
            .and_then(|feeds| feeds.iter().enumerate().find(|(_, f)| f["id"] == feed_id))
        else {
            continue;
        };
        let own_feed = (!feed.get("clients").is_some_and(Value::is_null)).then_some(fi as u16);
        let Some(&first) = pts.first() else { continue };
        let nearest_stop = (0..n)
            .filter(|&s| own_feed.is_none_or(|fi| tables.stops[s].feed == fi))
            .min_by(|&a, &b| graph::haversine(coords[a], first).total_cmp(&graph::haversine(coords[b], first)));
        if let Some(s) = nearest_stop
            && graph::haversine(coords[s], first) < 500.0
        {
            station_entrances[tables.stops[s].station as usize].extend(pts.iter().map(|&p| Entrance { own_feed, at: p }));
        }
    }
    station_entrances
}

fn link_stops(tables: &mut Tables, ctx: &LinkCtx<'_>, coords: &[[f64; 2]], station_entrances: &[Vec<Entrance>]) -> [[usize; 4]; 2] {
    let n = tables.stops.len();
    let links: Vec<((LinkRec, u8), (LinkRec, u8))> = (0..n)
        .into_par_iter()
        .map(|s| {
            let ens: Vec<_> = station_entrances[tables.stops[s].station as usize]
                .iter()
                .filter(|en| en.own_feed.is_none_or(|fi| tables.stops[s].feed == fi))
                .map(|en| en.at)
                .collect();
            (
                link_one(ctx.g, &ctx.snapper, &ctx.foot, &ctx.main_foot, coords[s], &ens),
                link_one(ctx.g, &ctx.snapper, &ctx.bike, &ctx.main_bike, coords[s], &ens),
            )
        })
        .collect();
    let local: Vec<_> = coords
        .par_iter()
        .map(|&p| {
            (
                local_link(ctx.g, &ctx.snapper, &ctx.foot, &ctx.main_foot, p),
                local_link(ctx.g, &ctx.snapper, &ctx.bike, &ctx.main_bike, p),
            )
        })
        .collect();
    tables.local_foot = local.iter().map(|l| l.0).collect();
    tables.local_bike = local.iter().map(|l| l.1).collect();
    let mut how = [[0usize; 4]; 2];
    for (s, (f, b)) in links.iter().enumerate() {
        tables.link_foot[s] = f.0;
        tables.link_bike[s] = b.0;
        how[0][f.1 as usize] += 1;
        how[1][b.1 as usize] += 1;
    }
    how
}

fn build_spatial_grid(coords: &[[f64; 2]]) -> HashMap<(i32, i32), Vec<u32>> {
    let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
    for (s, c) in coords.iter().enumerate() {
        grid.entry(((c[1] / FOOTPATH_CELL_DEG).floor() as i32, (c[0] / FOOTPATH_CELL_DEG).floor() as i32))
            .or_default()
            .push(s as u32);
    }
    grid
}

fn near_stops(grid: &HashMap<(i32, i32), Vec<u32>>, coords: &[[f64; 2]], c: [f64; 2], m: f64) -> Vec<u32> {
    let dy = (m / 111_000.0 / FOOTPATH_CELL_DEG).ceil() as i32;
    let dx = (m / (111_000.0 * c[1].to_radians().cos().max(0.1)) / FOOTPATH_CELL_DEG).ceil() as i32;
    let (cy, cx) = ((c[1] / FOOTPATH_CELL_DEG).floor() as i32, (c[0] / FOOTPATH_CELL_DEG).floor() as i32);
    let mut out = Vec::new();
    for y in cy - dy..=cy + dy {
        for x in cx - dx..=cx + dx {
            if let Some(v) = grid.get(&(y, x)) {
                out.extend(v.iter().copied().filter(|&o| graph::haversine(c, coords[o as usize]) <= m));
            }
        }
    }
    out
}

fn stop_footpaths(fp: &FootpathCtx<'_>, tree: &mut Tree, s: usize) -> Vec<[u32; 3]> {
    let reach_m = f64::from(FOOT_MAX_S) * 15.0 / 3.6;
    let mut out: Vec<[u32; 3]> = Vec::new();
    let lf = &fp.tables.link_foot[s];
    let candidates = near_stops(&fp.grid, fp.coords, fp.coords[s], reach_m);
    if lf.linked() {
        tree.forward_time(fp.link.g, &fp.link.foot, &snap_of(fp.link.g, lf), FOOT_MAX_S);
    }
    for &o in &candidates {
        if o as usize == s {
            continue;
        }
        let lo = &fp.tables.link_foot[o as usize];
        let routed = if lf.linked() && lo.linked() {
            tree.to_point(fp.link.g, &fp.link.foot, &snap_of(fp.link.g, lo))
                .map(|(_, _, t)| f64::from(t) + f64::from(lf.extra) + f64::from(lo.extra))
        } else {
            None
        };
        let same_station = fp.tables.stops[o as usize].station == fp.tables.stops[s].station;
        let straight = graph::haversine(fp.coords[s], fp.coords[o as usize]);
        let path = routed.map(|t| (t, 0)).or_else(|| {
            let kind = if same_station {
                1
            } else if straight < 50.0 {
                2
            } else {
                return None;
            };
            Some((straight * 1.5 / WALK_MPS, kind))
        });
        if let Some((t, kind)) = path.filter(|&(t, _)| t <= f64::from(FOOT_MAX_S) + 120.0) {
            out.push([o, t.round() as u32, kind]);
        }
    }
    // The feeds' rules, then the least change times.
    out.retain_mut(|p| {
        let o = p[0];
        match fp.stop_rules.get(&(s as u32, o)) {
            Some((3, _)) => return false,
            Some((2, min)) => p[1] = p[1].max(*min),
            _ => {}
        }
        p[1] = p[1].max(MIN_CHANGE_S);
        if fp.rail[s] && fp.rail[o as usize] && fp.tables.stops[o as usize].station == fp.tables.stops[s].station {
            p[1] = p[1].max(RAIL_CHANGE_S);
        }
        true
    });
    out.sort_unstable();
    out
}

fn build_footpaths(tables: &mut Tables, ctx: &LinkCtx<'_>, coords: &[[f64; 2]], rail: &[bool], stop_rules: &crate::build::StopRules) {
    // Footpaths: a walking tree of ten minutes from each linked stop, read at
    // every other stop within reach; only station and short street crossings
    // may fall back to the straight line.
    let n = tables.stops.len();
    let paths: Vec<Vec<[u32; 3]>> = {
        let fp = FootpathCtx {
            tables,
            link: ctx,
            coords,
            rail,
            stop_rules,
            grid: build_spatial_grid(coords),
        };
        (0..n)
            .into_par_iter()
            .map_init(|| Tree::new(ctx.g), |tree, s| stop_footpaths(&fp, tree, s))
            .collect()
    };
    tables.foot_out_at = Vec::with_capacity(n + 1);
    tables.foot_out.clear();
    tables.foot_kind.clear();
    tables.foot_out_at.push(0);
    let mut incoming: Vec<Vec<[u32; 2]>> = vec![Vec::new(); n];
    for (s, v) in paths.iter().enumerate() {
        tables.foot_out.extend(v.iter().map(|&[o, t, _]| [o, t]));
        tables.foot_kind.extend(v.iter().map(|p| p[2] as u8));
        tables.foot_out_at.push(tables.foot_out.len() as u32);
        for &[o, t, _] in v {
            incoming[o as usize].push([s as u32, t]);
        }
    }
    tables.foot_in_at = Vec::with_capacity(n + 1);
    tables.foot_in.clear();
    tables.foot_in_at.push(0);
    for v in incoming {
        tables.foot_in.extend(v);
        tables.foot_in_at.push(tables.foot_in.len() as u32);
    }
}

fn set_stop_change_times(tables: &mut Tables, stop_rules: &crate::build::StopRules) {
    // Changing at the same stop: the feed's rule, else nothing at a bus stop,
    // a minute at a tram or metro stop and two at a railway's.
    for s in 0..tables.stops.len() {
        let modes: Vec<u8> = tables.stop_routes[tables.stop_routes_at[s] as usize..tables.stop_routes_at[s + 1] as usize]
            .iter()
            .map(|&[r, _]| tables.lines[tables.routes[r as usize].line as usize].mode)
            .collect();
        let default = if modes.contains(&bikes::RAIL) {
            RAIL_CHANGE_S
        } else if modes.iter().any(|&m| !matches!(m, bikes::BUS | bikes::FERRY)) {
            MIN_CHANGE_S
        } else {
            0
        };
        tables.stop_change[s] = match stop_rules.get(&(s as u32, s as u32)) {
            Some((1, _)) => 0,
            Some((2, min)) => (*min).min(u32::from(u16::MAX)) as u16,
            _ => default as u16,
        };
    }
}

/// Links every stop for walking and riding, walks the footpaths between
/// them, and sets change times. Returns what it did, for the build's report.
pub fn link(tables: &mut Tables, g: &Graph, stop_rules: &crate::build::StopRules, entrances: &HashMap<String, Vec<[f64; 2]>>) -> Result<Value> {
    let started = std::time::Instant::now();
    let ctx = LinkCtx::new(g);
    let n = tables.stops.len();
    let (coords, rail) = {
        let tt = tables.view();
        let coords: Vec<[f64; 2]> = (0..n as u32).map(|s| tt.coord(s)).collect();
        let rail: Vec<bool> = (0..n as u32)
            .map(|s| tt.stop_routes(s).iter().any(|&[r, _]| tt.line_of(r).mode == bikes::RAIL))
            .collect();
        (coords, rail)
    };
    let station_entrances = collect_station_entrances(tables, &coords, entrances);
    let how = link_stops(tables, &ctx, &coords, &station_entrances);
    let linked_at = started.elapsed().as_secs_f64();
    build_footpaths(tables, &ctx, &coords, &rail, stop_rules);
    set_stop_change_times(tables, stop_rules);
    let stats = json!({
        "map": stamp(g),
        "foot": {"near": how[0][0], "entrance": how[0][1], "far": how[0][2], "none": how[0][3]},
        "bike": {"near": how[1][0], "entrance": how[1][1], "far": how[1][2], "none": how[1][3]},
        "localFoot": tables.local_foot.iter().filter(|l| l.linked()).count(),
        "localBike": tables.local_bike.iter().filter(|l| l.linked()).count(),
        "footpaths": tables.foot_out.len(),
        "linkSeconds": (linked_at * 10.0).round() / 10.0,
        "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
    });
    tables.meta["map"] = stamp(g);
    tables.meta["links"] = stats.clone();
    Ok(stats)
}
