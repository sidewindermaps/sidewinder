//! Building a graph from an OpenStreetMap extract and elevation tiles.
//!
//! Memory is what limits how big a region can be built. So nothing here is
//! kept per way or per stretch on the heap; the graph is never whole in
//! memory, as each section goes to the file as soon as it's done
//! (`section_writer.rs`); and the big arrays give their memory back the moment
//! they're dropped (`mapped_arrays.rs`).

use crate::dem::{self, Dem};
use crate::mapped_arrays::Big;
use crate::osm::{self, Extract};
use crate::restrictions::{RestrictionStats, Restrictions};
use crate::section_writer::GraphFile;
use anyhow::{Result, bail};
use rayon::prelude::*;
use sidewinder_core::geo::{bearing, haversine, point_along, to_deg};
use sidewinder_core::graph::{self, ColdWay, FORMAT, FORMAT_V5, Graph, HotEdge, HotWay, NONE, WayInfo};
use sidewinder_core::kinds::{Climb, Climb8};
use sidewinder_core::snap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A position along a Hilbert curve over the extract, for laying junctions
/// out so that neighbours in space are neighbours in memory.
fn hilbert(x: u32, y: u32) -> u64 {
    let (mut x, mut y) = (x as u64, y as u64);
    let n: u64 = 1 << 16;
    let mut d = 0u64;
    let mut s = n / 2;
    while s > 0 {
        let rx = ((x & s) > 0) as u64;
        let ry = ((y & s) > 0) as u64;
        d += s * s * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                x = n - 1 - x;
                y = n - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        s /= 2;
    }
    d
}

pub struct BuildStats {
    pub ways_read: usize,
    pub ways_kept: usize,
    pub nodes_used: usize,
    pub car_exits_skipped: usize,
    pub restrictions: RestrictionStats,
}

/// Each way's runs: its nodes in stretches the extract has, two or more long
/// (a node missing from the extract breaks a way in two). Calls `f` with the
/// way, where the run starts in `nodes`, and the run.
fn each_run(start: &[u32], nodes: &[u32], mut f: impl FnMut(u32, usize, &[u32])) {
    for (wi, w) in start.windows(2).enumerate() {
        let (a, b) = (w[0] as usize, w[1] as usize);
        let mut s = a;
        for i in a..=b {
            if i == b || nodes[i] == NONE {
                if i - s >= 2 {
                    f(wi as u32, s, &nodes[s..i]);
                }
                s = i + 1;
            }
        }
    }
}

/// Each stretch from junction to junction, in the order the ways come: calls
/// `f` with its way, where its points start in `nodes`, and how many there are.
fn each_stretch(start: &[u32], nodes: &[u32], junction: impl Fn(u32) -> bool, mut f: impl FnMut(u32, usize, usize)) {
    each_run(start, nodes, |wi, at, run| {
        let mut s = 0;
        for i in 1..run.len() {
            if junction(run[i]) || i == run.len() - 1 {
                if run[s] != run[i] {
                    f(wi, at + s, i - s + 1);
                }
                s = i;
            }
        }
    });
}

/// Junctions for the ways a traveller can see.
fn junctions(start: &[u32], nodes: &[u32], flags: &[u16], keep: impl Fn(u32) -> bool) -> Big<u8> {
    let n = flags.len();
    let mut junction: Big<u8> = Big::zeroed(n); // how often each node is used, then whether it's a junction
    each_run(start, nodes, |wi, _, run| {
        if !keep(wi) {
            return;
        }
        let last = run.len() - 1;
        for (i, &ix) in run.iter().enumerate() {
            let u = &mut junction[ix as usize];
            *u = u.saturating_add(if i == 0 || i == last { 2 } else { 1 });
        }
    });
    let force = osm::N_SIGNALS | osm::N_CROSSING | osm::N_BARRIER | osm::N_STOP | osm::N_GIVE_WAY;
    for (j, &f) in junction.iter_mut().zip(flags) {
        *j = (*j >= 2 || (*j >= 1 && f & force != 0)) as u8;
    }
    // A loop with one junction becomes two stretches, split in the middle.
    let mut ts = Vec::new();
    each_run(start, nodes, |wi, _, run| {
        if !keep(wi) {
            return;
        }
        ts.clear();
        ts.extend((0..run.len()).filter(|&i| junction[run[i] as usize] != 0));
        for w in ts.windows(2) {
            if run[w[0]] == run[w[1]] && w[1] - w[0] >= 2 {
                junction[run[(w[0] + w[1]) / 2] as usize] = 1;
            }
        }
    });

    junction
}

/// The graph in memory, for tests and tools: built in a scratch file, which
/// is mapped back and let go.
pub fn build(ex: Extract, dem: Option<&Dem>) -> Result<(Graph, BuildStats)> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!("sidewinder-{}-{}.swmap", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let built = build_file(ex, dem, serde_json::json!({}), &path);
    let _ = std::fs::remove_file(&path);
    built
}

/// Per run of stretches, while their lines are worked through.
#[derive(Default)]
struct Run {
    geom: Vec<[i32; 2]>,
    ele: Vec<i16>,
    len: Vec<f32>,
    climb: Vec<Climb>,
    climb_q: Vec<Climb8>,
    hot_edges: Vec<HotEdge>,
    bearing: Vec<[u16; 2]>,
    fwd: Vec<[f64; 2]>,
    bwd: Vec<[f64; 2]>,
    seg: Vec<f64>,
}

/// Stretches worked through at a time, on each core.
const RUN: usize = 1 << 14;

/// Number ways by their first stretch in the already spatial stretch order.
/// Ways without a stretch (e.g. an incomplete extract) stay at the end in
/// their old order. Stretch numbers and the order of parallel stretches do
/// not change: those decide snapping and search ties. Returns `(order, number)`
/// mapping new -> old and old -> new way indices.
fn spatial_ways(
    edge_way: &mut [u32],
    riding_speeds: &mut [graph::RidingSpeed],
    facility_facts: &mut [graph::FacilityFacts],
    rider_ways: &mut [sidewinder_core::rider_ends::RiderWay],
    way_sides: &mut Vec<u8>,
    count: usize,
) -> (Big<u32>, Big<u32>) {
    let mut number = Big::filled(count, NONE);
    let mut order = Big::with_capacity(count);
    for &old in edge_way.iter() {
        if number[old as usize] == NONE {
            number[old as usize] = order.len() as u32;
            order.push(old);
        }
    }
    for (old, new) in number.iter_mut().enumerate() {
        if *new == NONE {
            *new = order.len() as u32;
            order.push(old as u32);
        }
    }
    for way in edge_way {
        *way = number[*way as usize];
    }
    for speed in riding_speeds.iter_mut() {
        speed.way = number[speed.way as usize];
    }
    riding_speeds.sort_unstable_by_key(|s| s.way);
    for facts in facility_facts.iter_mut() {
        facts.way = number[facts.way as usize];
    }
    facility_facts.sort_unstable_by_key(|f| (f.way, f.against));
    for r in rider_ways.iter_mut() {
        r.way = number[r.way as usize];
    }
    rider_ways.sort_unstable_by_key(|r| r.way);
    assert_eq!(way_sides.len(), count);
    let mut remapped = vec![0; count];
    for (old, &new) in number.iter().enumerate() {
        remapped[new as usize] = way_sides[old];
    }
    *way_sides = remapped;
    (order, number)
}

/// Builds the graph into a file at `path`, recording `meta` (where the data
/// came from) in it, and gives it back mapped from there.
pub fn build_file(ex: Extract, dem: Option<&Dem>, meta: serde_json::Value, path: &Path) -> Result<(Graph, BuildStats)> {
    build_file_with_area(ex, dem, meta, &[], &[], path)
}

/// As build_file, with the region's own polygon cells (not its overlap band).
/// `within`, when not empty, is the cells the graph may claim as coverage: a
/// region's own area and its bands. Junctions outside it (a ferry's far end)
/// aren't counted.
pub fn build_file_with_area(
    ex: Extract,
    dem: Option<&Dem>,
    meta: serde_json::Value,
    area: &[[i32; 3]],
    within: &[[i32; 3]],
    path: &Path,
) -> Result<(Graph, BuildStats)> {
    build_file_with_format(ex, dem, meta, area, within, path, FORMAT)
}

struct GeometryMetrics {
    towers: Big<u32>,
    ne: usize,
    np: usize,
}

struct SectionSizes {
    nt: usize,
    ne: usize,
    np: usize,
    n_ways: usize,
    n_ferries: usize,
    n_car_ways: usize,
    n_car_signs: usize,
    n_str_offsets: usize,
    n_str_bytes: usize,
    n_facility_facts: usize,
    n_riding_speeds: usize,
    n_rider_ways: usize,
}

struct PreparedRestrictions {
    restrictions: Restrictions,
    via: crate::via_ways::Pending,
    car_restrictions: Restrictions,
    car_via: crate::via_ways::Pending,
}

struct StretchTopology {
    first: Big<u32>,
    edge_to: Big<u32>,
    edge_way: Big<u32>,
    src: Big<u32>,
    edge_geom: Big<u32>,
}

struct StreetContexts {
    spans: Vec<(u32, u32)>,
    street_context: Vec<[u32; 3]>,
    context_geom: Vec<[i32; 2]>,
}

struct Adjacency {
    first_out: Big<u32>,
    arc_de: Big<u32>,
}

struct WayTables {
    ways: osm::Ways,
    way_order: Big<u32>,
    way_flags: Vec<(u32, u32)>,
    str_offsets: Vec<u32>,
    str_bytes: Vec<u8>,
    meta: Vec<u8>,
}

struct JunctionScan {
    junction: Big<u8>,
    contexts: Vec<(usize, usize)>,
    n_ferries: usize,
}

struct JunctionOrderInput<'a> {
    ways: &'a osm::Ways,
    car_ways: &'a [sidewinder_core::car::CarWay],
    xy: &'a [[i32; 2]],
    towers: Big<u32>,
    junction: Big<u8>,
    node_ids: Big<i64>,
    node_flags: Big<u16>,
    restrictions: Vec<osm::Restriction>,
}

struct StretchesInput<'a> {
    nt: usize,
    ne: usize,
    tid: Big<u32>,
    way_start: Big<u32>,
    way_nodes: &'a [u32],
    exit_nodes: Vec<u32>,
}

struct WaysAndBansInput {
    nt: usize,
    n_ways: usize,
    first: Big<u32>,
    edge_to: Big<u32>,
    edge_way: Big<u32>,
    adj: Adjacency,
    street_context: Vec<[u32; 3]>,
    context_geom: Vec<[i32; 2]>,
    pr: PreparedRestrictions,
    riding_speeds: Vec<graph::RidingSpeed>,
    facility_facts: Vec<graph::FacilityFacts>,
    rider_ways: Vec<sidewinder_core::rider_ends::RiderWay>,
    way_sides: Vec<u8>,
    way_flags: Vec<(u32, u32)>,
    car_ways: Vec<sidewinder_core::car::CarWay>,
    car_signs: Vec<sidewinder_core::car::CarSign>,
    car_exits: Vec<sidewinder_core::car::CarExit>,
}

struct GeometryInput {
    ne: usize,
    src: Big<u32>,
    edge_geom: Big<u32>,
    way_nodes: Big<u32>,
    node_coord: Big<[i32; 2]>,
    contexts: Vec<(usize, usize)>,
    spans: Vec<(u32, u32)>,
}

fn find_junctions(ways: &osm::Ways, way_start: &[u32], way_nodes: &[u32], node_flags: &[u16]) -> Result<JunctionScan> {
    // Private roads create connections for scofflaw profiles, but must not change
    // the whole-street measurements that decide ordinary bike and walk routes.
    let mut ordinary = vec![false; ways.len()];
    let mut n_ferries = 0usize;
    ways.each(|first, ws| {
        for (i, w) in ws.iter().enumerate() {
            ordinary[first + i] = w.has(graph::W_BIKE | graph::W_FOOT) || w.has3(graph::W3_CLOSED);
            if w.has(graph::W_FERRY) {
                n_ferries += 1;
            }
        }
        Ok(())
    })?;
    let ordinary_junction = junctions(way_start, way_nodes, node_flags, |wi| ordinary[wi as usize]);
    let mut junction = junctions(way_start, way_nodes, node_flags, |_| true);
    // Keep artificial loop splits too, even if a private entrance now splits
    // that loop elsewhere.
    for (j, old) in junction.iter_mut().zip(&ordinary_junction) {
        *j |= *old;
    }
    let mut contexts = Vec::new();
    each_stretch(
        way_start,
        way_nodes,
        |ix| ordinary_junction[ix as usize] != 0,
        |wi, at, len| {
            if ordinary[wi as usize] && way_nodes[at + 1..at + len - 1].iter().any(|&ix| junction[ix as usize] != 0) {
                contexts.push((at, len));
            }
        },
    );
    Ok(JunctionScan { junction, contexts, n_ferries })
}

fn measure_geometry(junction: &[u8], way_start: &[u32], way_nodes: &[u32]) -> Result<GeometryMetrics> {
    let mut towers: Big<u32> = Big::with_capacity(junction.iter().filter(|&&j| j != 0).count());
    for (i, _) in junction.iter().enumerate().filter(|&(_, &j)| j != 0) {
        towers.push(i as u32);
    }
    let (mut ne, mut np) = (0usize, 0usize);
    each_stretch(
        way_start,
        way_nodes,
        |ix| junction[ix as usize] != 0,
        |_, _, len| {
            ne += 1;
            np += len;
        },
    );
    if ne > (NONE / 2) as usize || np > NONE as usize {
        bail!("{ne} stretches and {np} line points: more than a graph can number; build a smaller region");
    }
    Ok(GeometryMetrics { towers, ne, np })
}

fn create_sized_graph_file(path: &Path, format: u32, meta: serde_json::Value, as_of: Option<&str>, s: SectionSizes) -> Result<(GraphFile, Vec<u8>)> {
    let is_v5 = format == FORMAT_V5;
    let meta = {
        let mut m = meta;
        m["format"] = serde_json::json!(format);
        m["sidewinder"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
        m["osm_as_of"] = serde_json::json!(as_of);
        m["junctions"] = serde_json::json!(s.nt);
        m["stretches"] = serde_json::json!(s.ne);
        // The rules the stored crossing grids are built under (section 7).
        m["crossing_grids"] = serde_json::json!(sidewinder_core::crossings::GRIDS);
        // The signals-near-junctions bits stored with it (section 7).
        m["near_signals"] = serde_json::json!({"radius": sidewinder_core::cost::SIGNAL_RADIUS_M, "rules": sidewinder_core::cost::SIGNAL_RULES});
        serde_json::to_vec(&m).unwrap_or_default()
    };
    let mut out = GraphFile::create_with_format(path, format)?;
    for (name, bytes) in [
        ("node_coord", s.nt * size_of::<[i32; 2]>()),
        ("node_flags", s.nt * size_of::<u32>()),
        ("node_osm", s.nt * size_of::<i64>()),
        ("edge_geom", (s.ne + 1) * size_of::<u32>()),
        ("geom", s.np * size_of::<[i32; 2]>()),
        ("geom_ele", s.np * size_of::<i16>()),
        ("first_out", (s.nt + 1) * size_of::<u32>()),
        ("arc_de", s.ne * 2 * size_of::<u32>()),
        ("de_bearing", s.ne * 2 * size_of::<[u16; 2]>()),
        ("way_flags", s.n_ways * size_of::<u32>()),
        ("ferries", s.n_ferries * size_of::<graph::FerryInfo>()),
        ("way_sides", s.n_ways),
        ("car_ways", s.n_car_ways * 4),
        ("car_signs", s.n_car_signs * 16),
        ("str_offsets", s.n_str_offsets * size_of::<u32>()),
        ("str_bytes", s.n_str_bytes),
        ("meta", meta.len()),
        ("facility_facts", s.n_facility_facts * size_of::<graph::FacilityFacts>()),
        ("riding_speeds", s.n_riding_speeds * size_of::<graph::RidingSpeed>()),
        ("rider_ways", s.n_rider_ways * size_of::<sidewinder_core::rider_ends::RiderWay>()),
    ] {
        out.size(name, bytes)?;
    }
    if is_v5 {
        out.size("edges_hot", s.ne * size_of::<HotEdge>())?;
        out.size("edge_climb_q", s.ne * size_of::<Climb8>())?;
        out.size("ways_hot", s.n_ways * size_of::<HotWay>())?;
        out.size("ways_cold", s.n_ways * size_of::<ColdWay>())?;
    } else {
        out.size("edge_from", s.ne * size_of::<u32>())?;
        out.size("edge_to", s.ne * size_of::<u32>())?;
        out.size("edge_way", s.ne * size_of::<u32>())?;
        out.size("edge_len", s.ne * size_of::<f32>())?;
        out.size("edge_climb", s.ne * size_of::<Climb>())?;
        out.size("ways", s.n_ways * size_of::<WayInfo>())?;
    }
    Ok((out, meta))
}

fn prepare_junction_order(
    out: &mut GraphFile,
    car_exits: &mut [sidewinder_core::car::CarExit],
    input: JunctionOrderInput<'_>,
) -> Result<(Big<u32>, Vec<u32>, PreparedRestrictions)> {
    let JunctionOrderInput {
        ways,
        car_ways,
        xy,
        towers,
        junction,
        node_ids,
        node_flags,
        restrictions,
    } = input;
    let n = node_ids.len();
    let nt = towers.len();
    // What the junctions need from the node lists, gathered now so that the
    // lists can go.
    let mut osm: Big<i64> = Big::with_capacity(nt);
    let mut flags: Big<u16> = Big::with_capacity(nt);
    for &i in &towers {
        osm.push(node_ids[i as usize]);
        flags.push(node_flags[i as usize]);
    }
    let car_rs: Vec<_> = restrictions.to_vec();
    let (car_via, car_rs): (Vec<_>, Vec<_>) = car_rs.into_iter().partition(|r| !r.via_ways.is_empty());
    let car_via = crate::via_ways::Pending::prepare_car(car_via, ways, car_ways)?;
    let mut car_restrictions = Restrictions::prepare_car(
        car_rs,
        ways,
        |id| {
            let i = node_ids.binary_search(&id).ok()?;
            (junction[i] != 0).then_some((i as u32, node_flags[i]))
        },
        car_ways,
    )?;
    // Preserve the bike reader's original relation selection, including via-way rows.
    let restrictions: Vec<_> = restrictions.into_iter().filter(|r| !r.via_ways.is_empty() || !r.kind.is_empty()).collect();
    let (via, restrictions): (Vec<_>, Vec<_>) = restrictions.into_iter().partition(|r| !r.via_ways.is_empty());
    let via = crate::via_ways::Pending::prepare(via, ways)?;
    let mut restrictions = Restrictions::prepare(restrictions, ways, |id| {
        let i = node_ids.binary_search(&id).ok()?;
        (junction[i] != 0).then_some((i as u32, node_flags[i]))
    })?;
    // The reader collects exits only after finding their ID in node_ids;
    // missing neighbours can still leave that node outside every retained run.
    let exit_nodes: Vec<_> = car_exits
        .iter()
        .map(|e| node_ids.binary_search(&e.node).expect("car exit node must exist in node_ids") as u32)
        .collect();
    drop((node_ids, node_flags));

    // Junctions along a Hilbert curve, ties in id order: each key holds its
    // junction's place in `towers` below the curve's position.
    let (mut minx, mut miny, mut maxx, mut maxy) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for &i in &towers {
        let c = xy[i as usize];
        minx = minx.min(c[0]);
        maxx = maxx.max(c[0]);
        miny = miny.min(c[1]);
        maxy = maxy.max(c[1]);
    }
    let sx = ((maxx as f64 - minx as f64) / 65535.0).max(1.0);
    let sy = ((maxy as f64 - miny as f64) / 65535.0).max(1.0);
    let mut order: Big<u64> = Big::zeroed(nt);
    order.par_iter_mut().zip(towers.par_iter()).enumerate().for_each(|(k, (key, &i))| {
        let c = xy[i as usize];
        let d = hilbert(((c[0] as f64 - minx as f64) / sx) as u32, ((c[1] as f64 - miny as f64) / sy) as u32);
        *key = (d << 32) | k as u64;
    });
    order.par_sort_unstable();
    let place = |k: usize| order[k] as u32 as usize; // the k-th junction's place in `towers`
    for k0 in (0..nt).step_by(RUN) {
        let ks = k0..(k0 + RUN).min(nt);
        out.write("node_coord", k0, &ks.clone().map(|k| xy[towers[place(k)] as usize]).collect::<Vec<_>>())?;
        out.write("node_flags", k0, &ks.clone().map(|k| u32::from(flags[place(k)])).collect::<Vec<_>>())?;
        out.write("node_osm", k0, &ks.map(|k| osm[place(k)]).collect::<Vec<_>>())?;
    }
    drop((flags, osm));
    // Each node's junction number, NONE if it isn't one.
    let mut tid: Big<u32> = Big::filled(n, NONE);
    for (k, &key) in order.iter().enumerate() {
        tid[towers[key as u32 as usize] as usize] = k as u32;
    }
    restrictions.renumber(&tid);
    car_restrictions.renumber(&tid);
    for (exit, &ix) in car_exits.iter_mut().zip(&exit_nodes) {
        exit.location = tid[ix as usize];
    }
    drop((order, towers, junction));
    Ok((
        tid,
        exit_nodes,
        PreparedRestrictions {
            restrictions,
            via,
            car_restrictions,
            car_via,
        },
    ))
}

fn build_stretches(
    out: &mut GraphFile,
    input: StretchesInput<'_>,
    car_exits: &mut Vec<sidewinder_core::car::CarExit>,
    stats: &mut BuildStats,
) -> Result<StretchTopology> {
    let StretchesInput {
        nt,
        ne,
        tid,
        way_start,
        way_nodes,
        exit_nodes,
    } = input;
    // 2. Stretches between junctions, sorted by the junctions they join; two
    // that join the same pair keep the order they were made in. Counted
    // first, so that each goes straight into its place.
    let is_junction = |ix: u32| tid[ix as usize] != NONE;
    let mut first: Big<u32> = Big::zeroed(nt + 1);
    each_stretch(&way_start, way_nodes, is_junction, |_, at, _| {
        first[tid[way_nodes[at] as usize] as usize + 1] += 1;
    });
    for i in 0..nt {
        first[i + 1] += first[i];
    }
    let mut edge_to: Big<u32> = Big::zeroed(ne);
    let mut edge_way: Big<u32> = Big::zeroed(ne);
    // Where each stretch's points start in way_nodes, and (one along, to be
    // summed into where they'll start in the file) how many there are.
    let mut src: Big<u32> = Big::zeroed(ne);
    let mut edge_geom: Big<u32> = Big::zeroed(ne + 1);
    each_stretch(&way_start, way_nodes, is_junction, |wi, at, len| {
        let a = tid[way_nodes[at] as usize] as usize;
        let s = first[a] as usize;
        first[a] += 1;
        edge_to[s] = tid[way_nodes[at + len - 1] as usize];
        edge_way[s] = wi;
        src[s] = at as u32;
        edge_geom[s + 1] = len as u32;
    });
    drop((tid, way_start));
    // Each junction's share now starts where the next one's did.
    for i in (1..=nt).rev() {
        first[i] = first[i - 1];
    }
    first[0] = 0;
    let mut share = Vec::new();
    for a in 0..nt {
        let (lo, hi) = (first[a] as usize, first[a + 1] as usize);
        if hi - lo < 2 || edge_to[lo..hi].is_sorted() {
            continue;
        }
        share.clear();
        share.extend((lo..hi).map(|s| (edge_to[s], edge_way[s], src[s], edge_geom[s + 1])));
        share.sort_by_key(|e| e.0);
        for (s, e) in (lo..hi).zip(&share) {
            (edge_to[s], edge_way[s], src[s], edge_geom[s + 1]) = *e;
        }
    }
    // Resolve geometry-only exits against the final stretch order while the
    // importer node indices still exist. Junction exits use the tid above.
    let geometry_exits: std::collections::BTreeMap<_, _> = exit_nodes
        .iter()
        .enumerate()
        .filter(|&(i, _)| car_exits[i].location == NONE)
        .map(|(i, &ix)| (ix, i))
        .collect();
    for e in 0..ne {
        let at = src[e] as usize;
        for (point, &ix) in way_nodes[at..at + edge_geom[e + 1] as usize].iter().enumerate() {
            if let Some(&i) = geometry_exits.get(&ix) {
                car_exits[i].location = e as u32;
                car_exits[i].point = point as u32;
            }
        }
    }
    // Border cuts can leave an exit on a singleton run that each_stretch
    // discards. Size the section only after those unplaceable exits are gone.
    let exits_read = car_exits.len();
    car_exits.retain(|e| e.location != NONE);
    stats.car_exits_skipped = exits_read - car_exits.len();
    eprintln!("car exits: {}, {} without retained geometry, skipped", car_exits.len(), stats.car_exits_skipped);
    out.size("car_exit_points", car_exits.len() * size_of::<sidewinder_core::car::CarExit>())?;
    for e in 0..ne {
        edge_geom[e + 1] += edge_geom[e];
    }
    Ok(StretchTopology {
        first,
        edge_to,
        edge_way,
        src,
        edge_geom,
    })
}

fn build_street_contexts(out: &mut GraphFile, contexts: &[(usize, usize)], way_nodes: &[u32], xy: &[[i32; 2]], src: &[u32]) -> Result<StreetContexts> {
    let mut context_geom = Vec::new();
    let spans: Vec<(u32, u32)> = contexts
        .iter()
        .map(|&(at, len)| {
            let begin = context_geom.len() as u32;
            context_geom.extend(way_nodes[at..at + len].iter().map(|&ix| xy[ix as usize]));
            (begin, context_geom.len() as u32)
        })
        .collect();
    let mut street_context = Vec::new();
    for (e, &at) in src.iter().enumerate() {
        let i = contexts.partition_point(|&(start, _)| start <= at as usize);
        if i > 0 {
            let (start, len) = contexts[i - 1];
            if (at as usize) < start + len - 1 {
                let (begin, end) = spans[i - 1];
                street_context.push([e as u32, begin, end]);
            }
        }
    }
    out.size("street_context", street_context.len() * size_of::<[u32; 3]>())?;
    out.size("context_geom", context_geom.len() * size_of::<[i32; 2]>())?;
    Ok(StreetContexts {
        spans,
        street_context,
        context_geom,
    })
}

fn write_edges_and_adjacency(out: &mut GraphFile, is_v5: bool, nt: usize, st: &StretchTopology) -> Result<Adjacency> {
    if !is_v5 {
        let mut from = Vec::with_capacity(RUN);
        let mut written = 0;
        for a in 0..nt {
            for _ in st.first[a]..st.first[a + 1] {
                from.push(a as u32);
                if from.len() == RUN {
                    out.write("edge_from", written, &from)?;
                    written += from.len();
                    from.clear();
                }
            }
        }
        out.write("edge_from", written, &from)?;
        out.write("edge_to", 0, &st.edge_to)?;
    }
    out.write("edge_geom", 0, &st.edge_geom)?;

    // 3. Adjacency: every direction out of each junction.
    let mut first_out: Big<u32> = Big::zeroed(nt + 1);
    for a in 0..nt {
        for e in st.first[a] as usize..st.first[a + 1] as usize {
            first_out[a + 1] += 1;
            first_out[st.edge_to[e] as usize + 1] += 1;
        }
    }
    for i in 0..nt {
        first_out[i + 1] += first_out[i];
    }
    let mut pos = Big::copy_of(&first_out[..nt]);
    let mut arc_de: Big<u32> = Big::zeroed(first_out[nt] as usize);
    for a in 0..nt {
        for e in st.first[a] as usize..st.first[a + 1] as usize {
            let b = st.edge_to[e] as usize;
            arc_de[pos[a] as usize] = (e * 2) as u32;
            pos[a] += 1;
            arc_de[pos[b] as usize] = (e * 2 + 1) as u32;
            pos[b] += 1;
        }
    }
    out.write("first_out", 0, &first_out)?;
    out.write("arc_de", 0, &arc_de)?;
    Ok(Adjacency { first_out, arc_de })
}

struct ResolvedWays {
    way_order: Big<u32>,
    way_flags: Vec<(u32, u32)>,
}

fn resolve_and_write_ways_and_bans(out: &mut GraphFile, is_v5: bool, input: WaysAndBansInput, stats: &mut BuildStats) -> Result<ResolvedWays> {
    let WaysAndBansInput {
        nt,
        n_ways,
        first,
        edge_to,
        mut edge_way,
        adj,
        street_context,
        context_geom,
        mut pr,
        mut riding_speeds,
        mut facility_facts,
        mut rider_ways,
        mut way_sides,
        mut way_flags,
        car_ways,
        mut car_signs,
        car_exits,
    } = input;
    let (turn_bans, flags) = pr.restrictions.resolve(&edge_way, &adj.first_out, &adj.arc_de);
    let car_usable = |de: u32| {
        let c = car_ways[edge_way[(de / 2) as usize] as usize];
        if de & 1 == 0 { c.fwd > 0 } else { c.bwd > 0 }
    };
    let (car_bans, car_flags) = pr.car_restrictions.resolve_with(&edge_way, &adj.first_out, &adj.arc_de, car_usable);
    let car_expanded = pr.car_via.resolve_with(&edge_way, &adj.first_out, &adj.arc_de, &edge_to, &first, car_usable);
    eprintln!(
        "car restrictions: {} used, {} skipped, {} banned turns; via-way: {} used, {} skipped ({} states, {} turns)",
        pr.car_restrictions.stats.used,
        pr.car_restrictions.stats.skipped(),
        car_bans.len(),
        pr.car_via.stats.used,
        pr.car_via.stats.skipped(),
        car_expanded.states.len(),
        car_expanded.turns.len(),
    );
    let expanded = pr.via.resolve(&edge_way, &adj.first_out, &adj.arc_de, &edge_to, &first);
    // Restriction preparation relies on OSM-id order. Resolve both node and
    // via-way rules to stretch directions before changing any way numbers;
    // their stored sections then need no remapping. Street contexts are also
    // stretch-indexed, and strings keep their existing IDs.
    let (way_order, way_number) = spatial_ways(&mut edge_way, &mut riding_speeds, &mut facility_facts, &mut rider_ways, &mut way_sides, n_ways);
    for sign in &mut car_signs {
        sign.way = way_number[sign.way as usize];
    }
    car_signs.sort_unstable_by_key(|s| s.way);
    for entry in &mut way_flags {
        entry.0 = way_number[entry.0 as usize];
    }
    way_flags.sort_unstable_by_key(|e| e.0);
    drop(way_number);
    let remapped_cars: Vec<_> = way_order.iter().map(|&old| car_ways[old as usize]).collect();
    drop(car_ways);
    let car_ways = remapped_cars;
    if is_v5 {
        let mut hot = Vec::with_capacity(RUN);
        let mut written = 0;
        for a in 0..nt {
            for e in first[a] as usize..first[a + 1] as usize {
                hot.push(HotEdge {
                    from: a as u32,
                    to: edge_to[e],
                    way: edge_way[e],
                    len: 0.0,
                });
                if hot.len() == RUN {
                    out.write("edges_hot", written, &hot)?;
                    written += hot.len();
                    hot.clear();
                }
            }
        }
        out.write("edges_hot", written, &hot)?;
    } else {
        out.write("edge_way", 0, &edge_way)?;
    }
    stats.restrictions = pr.restrictions.stats;
    stats.restrictions.via = pr.via.stats;
    out.size("turn_bans", turn_bans.len() * size_of::<[u32; 2]>())?;
    out.write("turn_bans", 0, &turn_bans)?;
    out.write("way_sides", 0, &way_sides)?;
    drop(way_sides);
    out.write("facility_facts", 0, &facility_facts)?;
    drop(facility_facts);
    out.write("riding_speeds", 0, &riding_speeds)?;
    out.write("street_context", 0, &street_context)?;
    out.write("context_geom", 0, &context_geom)?;
    drop((street_context, context_geom, riding_speeds));
    for (v, flags) in flags {
        out.write("node_flags", v as usize, &[u32::from(flags)])?;
    }
    out.size("via_states", expanded.states.len() * size_of::<u32>())?;
    out.size("via_turns", expanded.turns.len() * size_of::<[u32; 3]>())?;
    out.size("via_back", expanded.back.len() * size_of::<[u32; 2]>())?;
    out.size("via_clones", expanded.clones.len() * size_of::<[u32; 2]>())?;
    out.write("via_states", 0, &expanded.states)?;
    out.write("via_turns", 0, &expanded.turns)?;
    out.write("via_back", 0, &expanded.back)?;
    out.write("via_clones", 0, &expanded.clones)?;
    for &v in &expanded.junctions {
        // Preserve ordinary node and pair-ban flags already written.
        let flag = out.read_flag(v)? | u32::from(sidewinder_core::kinds::N_VIA_BAN);
        out.write("node_flags", v as usize, &[flag])?;
    }
    drop(expanded);
    out.size("car_turn_bans", car_bans.len() * 8)?;
    out.size("car_via_states", car_expanded.states.len() * 4)?;
    out.size("car_via_turns", car_expanded.turns.len() * 12)?;
    out.size("car_via_back", car_expanded.back.len() * 8)?;
    out.size("car_via_clones", car_expanded.clones.len() * 8)?;
    out.write("car_ways", 0, &car_ways)?;
    out.write("car_signs", 0, &car_signs)?;
    out.write("car_exit_points", 0, &car_exits)?;
    out.write("car_turn_bans", 0, &car_bans)?;
    out.write("car_via_states", 0, &car_expanded.states)?;
    out.write("car_via_turns", 0, &car_expanded.turns)?;
    out.write("car_via_back", 0, &car_expanded.back)?;
    out.write("car_via_clones", 0, &car_expanded.clones)?;
    // After every section before it has its length.
    out.write("rider_ways", 0, &rider_ways)?;
    eprintln!(
        "private streets: {} ends-only by bike, {} on foot",
        rider_ways.iter().filter(|r| r.modes & sidewinder_core::rider_ends::RIDER_BIKE != 0).count(),
        rider_ways.iter().filter(|r| r.modes & sidewinder_core::rider_ends::RIDER_FOOT != 0).count()
    );
    drop(rider_ways);
    for v in car_flags.iter().map(|r| r.0).chain(car_expanded.junctions.iter().copied()) {
        let flag = out.read_flag(v)? | u32::from(sidewinder_core::kinds::N_CAR_BAN);
        out.write("node_flags", v as usize, &[flag])?;
    }
    eprintln!("car signs: {}", car_signs.len());
    Ok(ResolvedWays { way_order, way_flags })
}

fn write_geometry_and_dem(out: &GraphFile, is_v5: bool, dem: Option<&Dem>, input: GeometryInput) -> Result<()> {
    let GeometryInput {
        ne,
        src,
        edge_geom,
        way_nodes,
        node_coord,
        contexts,
        spans,
    } = input;
    // 4. Each stretch's line, and what's worked out from it: its length,
    // climbing, the bearings at both ends of each direction (judged over
    // 10 m), and each point's elevation. A run of stretches at a time on
    // every core, written straight to the file.
    // Whole-street climbs are shared by all pieces split by private entrances.
    // Work each out once, where its first piece is visited in the parallel,
    // spatially ordered geometry pass. A separate sweep would decode tiles
    // serially, then evict most of them before that pass on a large extract.
    let xy: &[[i32; 2]] = &node_coord;
    let context_values: Vec<OnceLock<(f64, Climb)>> = (0..contexts.len()).map(|_| OnceLock::new()).collect();
    let deg = |p: &[i32; 2]| [to_deg(p[0]), to_deg(p[1])];
    let cd = |b: f64| ((b * 100.0).round() as u32 % 36000) as u16;
    // Give work stealing a nearby window of runs, rather than the whole
    // country: distant workers would compete for the same bounded tile cache.
    // Four runs per worker leave room to balance tile reads and long lines.
    let runs = ne.div_ceil(RUN);
    let window = rayon::current_num_threads() * 4;
    for first in (0..runs).step_by(window) {
        (first..(first + window).min(runs))
            .into_par_iter()
            .try_for_each_init(Run::default, |r, c| -> Result<()> {
                let (e0, e1) = (c * RUN, ((c + 1) * RUN).min(ne));
                let base = edge_geom[e0] as usize;
                // The run's stretches are a small patch of terrain: mostly one tile.
                let mut elevation = dem.map(|d| d.sampler());
                r.geom.clear();
                for e in e0..e1 {
                    let at = src[e] as usize;
                    let len = (edge_geom[e + 1] - edge_geom[e]) as usize;
                    r.geom.extend(way_nodes[at..at + len].iter().map(|&ix| xy[ix as usize]));
                }
                r.len.clear();
                r.climb.clear();
                r.bearing.clear();
                for e in e0..e1 {
                    let pts = &r.geom[edge_geom[e] as usize - base..edge_geom[e + 1] as usize - base];
                    r.fwd.clear();
                    r.fwd.extend(pts.iter().map(deg));
                    r.seg.clear();
                    r.seg.extend(r.fwd.windows(2).map(|w| haversine(w[0], w[1])));
                    let metres: f64 = r.seg.iter().sum();
                    r.len.push(metres as f32);
                    let at = src[e] as usize;
                    let i = contexts.partition_point(|&(start, _)| start <= at);
                    let old = i.checked_sub(1).filter(|&i| at < contexts[i].0 + contexts[i].1 - 1);
                    let climb = if let Some(i) = old {
                        let &(length, mut climb) = context_values[i].get_or_init(|| {
                            let (at, len) = contexts[i];
                            let pts: Vec<_> = way_nodes[at..at + len].iter().map(|&ix| deg(&xy[ix as usize])).collect();
                            let lengths: Vec<_> = pts.windows(2).map(|p| haversine(p[0], p[1])).collect();
                            let climb = elevation.as_mut().and_then(|s| dem::climb(s, &pts, &lengths)).unwrap_or_default();
                            (lengths.iter().sum::<f64>(), climb)
                        });
                        let share = (metres / length.max(1e-9)) as f32;
                        climb.up *= share;
                        climb.down *= share;
                        climb
                    } else {
                        elevation.as_mut().and_then(|s| dem::climb(s, &r.fwd, &r.seg)).unwrap_or_default()
                    };
                    r.climb.push(climb);
                    r.bwd.clear();
                    r.bwd.extend(r.fwd.iter().rev());
                    // point_along interpolates the short longitude arc, so
                    // samples crossing ±180 keep the direction of travel.
                    let (ahead, behind) = (point_along(&r.fwd, 10.0), point_along(&r.bwd, 10.0));
                    let (start, end) = (r.fwd[0], r.fwd[r.fwd.len() - 1]);
                    r.bearing.push([cd(bearing(start, ahead)), cd(bearing(behind, end))]);
                    r.bearing.push([cd(bearing(end, behind)), cd(bearing(ahead, start))]);
                }
                r.ele.clear();
                r.ele.extend(r.geom.iter().map(|&p| {
                    elevation
                        .as_mut()
                        .and_then(|s| s.elevation(to_deg(p[0]), to_deg(p[1])))
                        .map_or(i16::MIN, |z| (z * 10.0).round().clamp(-32000.0, 32000.0) as i16)
                }));
                out.write("geom", base, &r.geom)?;
                out.write("geom_ele", base, &r.ele)?;
                if is_v5 {
                    r.hot_edges.resize(e1 - e0, HotEdge::default());
                    out.read("edges_hot", e0, &mut r.hot_edges)?;
                    for (he, &len) in r.hot_edges.iter_mut().zip(&r.len) {
                        he.len = len;
                    }
                    out.write("edges_hot", e0, &r.hot_edges)?;
                    r.climb_q.clear();
                    r.climb_q.extend(r.climb.iter().map(|&c| Climb8::from_climb(c)));
                    out.write("edge_climb_q", e0, &r.climb_q)?;
                } else {
                    out.write("edge_len", e0, &r.len)?;
                    out.write("edge_climb", e0, &r.climb)?;
                }
                out.write("de_bearing", e0 * 2, &r.bearing)?;
                Ok(())
            })?;
    }
    drop((src, edge_geom, way_nodes, contexts, context_values, spans));
    drop(node_coord);
    if let Some(dem) = dem {
        dem.release_tiles();
    }
    Ok(())
}

fn write_ways_and_meta(out: &mut GraphFile, is_v5: bool, n_ferries: usize, tables: WayTables) -> Result<()> {
    // 5. The ways, ferry metadata, spare way flags, strings, and build meta.
    let WayTables {
        ways,
        way_order,
        way_flags,
        str_offsets,
        str_bytes,
        meta,
    } = tables;
    let n_ways = ways.len();
    let mut ferries = Vec::with_capacity(n_ferries);
    ways.in_order(&way_order, |first, ws| {
        let mut clean = ws.to_vec();
        for (i, w) in clean.iter_mut().enumerate() {
            if w.has(graph::W_FERRY) {
                let length_m = if w.bike_speed_bwd < 0.0 { -w.bike_speed_bwd } else { 0.0 };
                ferries.push(graph::FerryInfo {
                    way: (first + i) as u32,
                    duration_s: w.bike_speed_fwd,
                    length_m,
                    flags: 0,
                });
                w.bike_speed_fwd = 0.0;
                w.bike_speed_bwd = 0.0;
            }
        }
        if is_v5 {
            let mut hot = Vec::with_capacity(clean.len());
            let mut cold = Vec::with_capacity(clean.len());
            for w in &clean {
                let (h, c) = graph::split_way(w, &str_offsets, &str_bytes);
                hot.push(h);
                cold.push(c);
            }
            out.write("ways_hot", first, &hot)?;
            out.write("ways_cold", first, &cold)
        } else {
            out.write("ways", first, &clean)
        }
    })?;
    drop((ways, way_order));
    out.write("ferries", 0, &ferries)?;
    drop(ferries);
    let mut flag_buf = vec![0u32; RUN];
    let mut fi = 0usize;
    for first in (0..n_ways).step_by(RUN) {
        let len = (n_ways - first).min(RUN);
        let end = first + len;
        let slice = &mut flag_buf[..len];
        slice.fill(0);
        while fi < way_flags.len() && (way_flags[fi].0 as usize) < end {
            let (w, bits) = way_flags[fi];
            slice[w as usize - first] = bits;
            fi += 1;
        }
        out.write("way_flags", first, slice)?;
    }
    drop((flag_buf, way_flags));
    out.write("str_offsets", 0, &str_offsets)?;
    out.write("str_bytes", 0, &str_bytes)?;
    out.write("meta", 0, &meta)?;
    Ok(())
}

fn write_snap_index(out: &mut GraphFile) -> Result<()> {
    // 6. The snapping index, worked out by core from the file so far, as
    // graph::save works it out from a graph in memory.
    for name in [
        "snap",
        "coverage",
        "coverage_bbox",
        "area",
        "cross_streets",
        "cross_bridges",
        "cross_lights",
        "cross_stops",
        "near_signals",
        "car_ends",
        "car_islands",
        "bike_ends",
        "foot_ends",
        "rider_end_bits",
        "rider_islands",
        "graph_id",
    ] {
        out.size(name, 0)?;
    }
    out.write_table()?;
    out.reach("snap")?;
    // SAFETY: the pass returns owned words; no reference to its mapping escapes.
    let index = unsafe { out.with_graph(|g| Ok(snap::build_index(g))) }?;
    out.size("snap", index.len() * size_of::<u32>())?;
    out.write("snap", 0, &index)?;
    out.write_table()?;
    Ok(())
}

fn write_coverage_section(out: &mut GraphFile, area: &[[i32; 3]], within: &[[i32; 3]]) -> Result<()> {
    out.reach("coverage")?;
    // SAFETY: returns owned coverage rows and bbox; mapping drops before write.
    let (bbox, rows) = unsafe {
        out.with_graph(|g| {
            let (mut bbox, mut rows) = sidewinder_core::coverage::rider_cells(g);
            if !within.is_empty() {
                rows = sidewinder_core::coverage::clip(&rows, within);
                bbox = sidewinder_core::coverage::clip_bbox(bbox, &rows);
            }
            Ok((bbox, rows))
        })
    }?;
    out.size("coverage", std::mem::size_of_val(rows.as_slice()))?;
    out.write("coverage", 0, &rows)?;
    out.size("coverage_bbox", size_of::<[i32; 4]>())?;
    out.write("coverage_bbox", 0, &[bbox])?;
    out.size("area", std::mem::size_of_val(area))?;
    out.write("area", 0, area)?;
    Ok(())
}

fn write_rider_crossings(out: &mut GraphFile) -> Result<()> {
    out.reach_end()?;
    out.write_table()?;
    // SAFETY: returns owned crossing grids; mapping drops before write.
    let crossings = unsafe { out.with_graph(|g| Ok(sidewinder_core::crossings::Index::new(g))) }?;
    for (name, list) in ["cross_streets", "cross_bridges", "cross_lights"].into_iter().zip(crossings.lists()) {
        out.size(name, std::mem::size_of_val(list))?;
        out.write(name, 0, list)?;
    }
    out.size("cross_stops", std::mem::size_of_val(crossings.stops()))?;
    out.write("cross_stops", 0, crossings.stops())?;
    drop(crossings);
    out.reach_end()?;
    out.write_table()?;
    // SAFETY: returns owned signal bitset; mapping drops before write.
    let signals = unsafe { out.with_graph(|g| Ok(sidewinder_core::cost::signals_within(g, sidewinder_core::cost::SIGNAL_RADIUS_M))) }?;
    out.size("near_signals", std::mem::size_of_val(signals.as_slice()))?;
    out.write("near_signals", 0, &signals)?;
    drop(signals);
    out.reach_end()?;
    out.write_table()?;
    Ok(())
}

fn write_car_connectivity(out: &mut GraphFile) -> Result<()> {
    // SAFETY: returns owned car_ends rows; mapping drops before write.
    let (ends, areas, pieces) = unsafe { out.with_graph(|g| Ok(crate::car_network::ends(g))) }?;
    out.size("car_ends", ends.len() * 8)?;
    out.write("car_ends", 0, &ends)?;
    eprintln!("car ends: {areas} areas, {pieces} enclosed public pieces, {} stretches", ends.len());
    drop(ends);
    out.reach_end()?;
    out.write_table()?;
    // SAFETY: returns owned car_islands bitset; mapping drops before write.
    let (islands, components, count) = unsafe {
        out.with_graph(|g| {
            eprintln!(
                "car barriers: {}",
                g.node_flags
                    .iter()
                    .filter(|&&f| f & u32::from(sidewinder_core::kinds::N_BLOCKS_CAR) != 0)
                    .count()
            );
            Ok(crate::car_network::islands(g))
        })
    }?;
    out.size("car_islands", islands.len() * 4)?;
    out.write("car_islands", 0, &islands)?;
    eprintln!("car islands: {components} small SCCs, {count} island stretches");
    Ok(())
}

fn write_rider_connectivity(out: &mut GraphFile) -> Result<()> {
    // Private streets for riders, a mode at a time, after the car's.
    let mut end_bits = Vec::new();
    let mut opened_islands = Vec::new();
    for (foot, name) in [(false, "bike_ends"), (true, "foot_ends")] {
        out.reach_end()?;
        out.write_table()?;
        // SAFETY: returns owned rider connectivity facts; mapping drops before write.
        let facts = unsafe { out.with_graph(|g| Ok(crate::rider_network::mode(g, foot))) }?;
        out.size(name, facts.ends.len() * 8)?;
        out.write(name, 0, &facts.ends)?;
        eprintln!(
            "{name}: {} areas, {} enclosed public pieces, {} stretches, {} ends-only; {} private gates, {} open into an area; {} island stretches",
            facts.areas,
            facts.enclosed,
            facts.ends.len(),
            facts.end_bits.iter().map(|w| w.count_ones()).sum::<u32>(),
            facts.gates,
            facts.open_gates,
            facts.islands.iter().map(|w| w.count_ones()).sum::<u32>()
        );
        end_bits.extend(facts.end_bits);
        opened_islands.extend(facts.islands);
    }
    out.size("rider_end_bits", end_bits.len() * 4)?;
    out.write("rider_end_bits", 0, &end_bits)?;
    out.size("rider_islands", opened_islands.len() * 4)?;
    out.write("rider_islands", 0, &opened_islands)?;
    Ok(())
}

/// Like `build_file_with_area`, selecting the output `.swmap` binary format
/// (`4` for `SWMAP004`, `5` for `SWMAP005` hot/cold layout).
pub fn build_file_with_format(
    ex: Extract,
    dem: Option<&Dem>,
    meta: serde_json::Value,
    area: &[[i32; 3]],
    within: &[[i32; 3]],
    path: &Path,
    format: u32,
) -> Result<(Graph, BuildStats)> {
    anyhow::ensure!(
        format == FORMAT || format == FORMAT_V5,
        "unsupported graph format {format} (expected {FORMAT} or {FORMAT_V5})"
    );
    let is_v5 = format == FORMAT_V5;
    let mut previous = std::time::Instant::now();
    let mut timings = Vec::new();
    let mut mark = |name: &str| {
        let now = std::time::Instant::now();
        let (reads, seconds) = dem.map_or((0, 0.0), Dem::work);
        timings.push(format!(
            "{name} {:.3}s ({reads} reads, {seconds:.3}s DEM work)",
            now.duration_since(previous).as_secs_f64()
        ));
        if sidewinder_core::env::var_os("BUILD_PEAKS").is_some() {
            eprintln!("{name}: peak bytes {}", sidewinder_core::memory::peak_rss_bytes());
        }
        previous = now;
    };
    let Extract {
        as_of,
        ways_read,
        countries: _,
        ways,
        riding_speeds,
        facility_facts,
        way_sides,
        way_flags,
        car_ways,
        car_signs,
        mut car_exits,
        rider_ways,
        way_start,
        way_nodes,
        node_ids,
        node_coord,
        node_flags,
        str_offsets,
        str_bytes,
        restrictions,
    } = ex;
    let mut stats = BuildStats {
        ways_read,
        ways_kept: ways.len(),
        nodes_used: node_ids.len(),
        car_exits_skipped: 0,
        restrictions: RestrictionStats::default(),
    };

    let JunctionScan { junction, contexts, n_ferries } = find_junctions(&ways, &way_start, &way_nodes, &node_flags)?;
    mark("junctions");

    let metrics = measure_geometry(&junction, &way_start, &way_nodes)?;
    let nt = metrics.towers.len();
    let ne = metrics.ne;
    let (mut out, meta_bytes) = create_sized_graph_file(
        path,
        format,
        meta,
        as_of.as_deref(),
        SectionSizes {
            nt,
            ne,
            np: metrics.np,
            n_ways: ways.len(),
            n_ferries,
            n_car_ways: car_ways.len(),
            n_car_signs: car_signs.len(),
            n_str_offsets: str_offsets.len(),
            n_str_bytes: str_bytes.len(),
            n_facility_facts: facility_facts.len(),
            n_riding_speeds: riding_speeds.len(),
            n_rider_ways: rider_ways.len(),
        },
    )?;

    let (tid, exit_nodes, prepared_restrictions) = prepare_junction_order(
        &mut out,
        &mut car_exits,
        JunctionOrderInput {
            ways: &ways,
            car_ways: &car_ways,
            xy: &node_coord,
            towers: metrics.towers,
            junction,
            node_ids,
            node_flags,
            restrictions,
        },
    )?;
    mark("junction order");

    let st = build_stretches(
        &mut out,
        StretchesInput {
            nt,
            ne,
            tid,
            way_start,
            way_nodes: &way_nodes,
            exit_nodes,
        },
        &mut car_exits,
        &mut stats,
    )?;
    mark("stretches");

    let sc = build_street_contexts(&mut out, &contexts, &way_nodes, &node_coord, &st.src)?;
    let adj = write_edges_and_adjacency(&mut out, is_v5, nt, &st)?;
    mark("edges");

    let ResolvedWays { way_order, way_flags } = resolve_and_write_ways_and_bans(
        &mut out,
        is_v5,
        WaysAndBansInput {
            nt,
            n_ways: ways.len(),
            first: st.first,
            edge_to: st.edge_to,
            edge_way: st.edge_way,
            adj,
            street_context: sc.street_context,
            context_geom: sc.context_geom,
            pr: prepared_restrictions,
            riding_speeds,
            facility_facts,
            rider_ways,
            way_sides,
            way_flags,
            car_ways,
            car_signs,
            car_exits,
        },
        &mut stats,
    )?;
    mark("adjacency");

    write_geometry_and_dem(
        &out,
        is_v5,
        dem,
        GeometryInput {
            ne,
            src: st.src,
            edge_geom: st.edge_geom,
            way_nodes,
            node_coord,
            contexts,
            spans: sc.spans,
        },
    )?;
    mark("geometry");

    write_ways_and_meta(
        &mut out,
        is_v5,
        n_ferries,
        WayTables {
            ways,
            way_order,
            way_flags,
            str_offsets,
            str_bytes,
            meta: meta_bytes,
        },
    )?;
    mark("ways");

    write_snap_index(&mut out)?;
    mark("snap");

    // 7. Startup indexes from the mapped graph, computed in read-only passes
    // whose mappings are dropped before writing each section to disk.
    write_coverage_section(&mut out, area, within)?;
    mark("coverage");

    write_rider_crossings(&mut out)?;
    mark("rider crossings");

    // Append connectivity only after the large importer and rider workspaces go.
    write_car_connectivity(&mut out)?;
    mark("car connectivity");

    write_rider_connectivity(&mut out)?;
    mark("rider connectivity");

    out.reach_end()?;
    out.write_table()?;
    // 8. Canonical 16-byte content digest (`graph_id`), validated by every sidecar.
    // SAFETY: returns owned 16-byte digest; mapping drops before write.
    let graph_id = unsafe { out.with_graph(|g| Ok(graph::compute_graph_id(g))) }?;
    out.size("graph_id", graph_id.len())?;
    out.write("graph_id", 0, &graph_id)?;
    out.reach_end()?;
    out.write_table()?;
    out.finish()?;
    let g = graph::load(path)?;
    mark("crossings");
    eprintln!("build steps: {}", timings.join("; "));
    Ok((g, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osm::{Restriction, Ways};
    use sidewinder_core::cost::{Metric, Params};
    use sidewinder_core::kinds::N_TURN_BAN;
    use sidewinder_core::search::{Search, Snap, Tree};

    #[test]
    fn split_street_climbs_match_the_whole_street_across_tiles_and_workers() {
        // One ordinary street crosses a tile boundary. Private entrances split
        // it into enough pieces to share its context across parallel runs.
        let count = RUN + 2;
        let mut points: Vec<[i32; 2]> = (0..count).map(|i| [-5_000_000 + (10_000_000 * i / (count - 1)) as i32, 5_000_000]).collect();
        let street_points = points.clone();
        points.extend(street_points[1..count - 1].iter().map(|p| [p[0], p[1] + 1000]));
        let mut nodes: Vec<u32> = (0..count as u32).collect();
        let mut start = vec![0, count as u32];
        let mut ways = vec![crate::tags::way_info(&[("highway", "residential")][..], 1, &mut |_| 0).unwrap().0];
        for i in 1..count - 1 {
            nodes.extend([i as u32, (count + i - 1) as u32]);
            start.push(nodes.len() as u32);
            ways.push(
                crate::tags::way_info(&[("highway", "service"), ("access", "private"), ("foot", "no")][..], i as i64 + 1, &mut |_| 0)
                    .unwrap()
                    .0,
            );
        }
        let dir = std::env::temp_dir().join(format!("sidewinder-context-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for lon in [-1, 0] {
            let f = std::fs::File::create(dir.join(format!("{}.tif", dem::tile_name(0, lon)))).unwrap();
            let mut enc = tiff::encoder::TiffEncoder::new(f).unwrap();
            let heights: Vec<f32> = (0..16).map(|i| 100.0 + lon as f32 * 20.0 + [0.0, 10.0, 0.0, 5.0][i % 4]).collect();
            enc.write_image::<tiff::encoder::colortype::Gray32Float>(4, 4, &heights).unwrap();
        }
        for missing in [false, true] {
            if missing {
                std::fs::remove_file(dir.join(format!("{}.tif", dem::tile_name(0, 0)))).unwrap();
            }
            let dem = Dem::load_dir(&dir).unwrap().cleaned();
            let pts: Vec<_> = street_points.iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
            let lengths: Vec<_> = pts.windows(2).map(|w| haversine(w[0], w[1])).collect();
            let whole = dem::climb(&mut dem.sampler(), &pts, &lengths).unwrap_or_default();
            if !missing {
                assert!(whole.up > 0.0 && whole.down > 0.0);
            }
            let length: f64 = lengths.iter().sum();
            let mut previous = None;
            for threads in [1, 4] {
                let ex = Extract {
                    riding_speeds: Vec::new(),
                    facility_facts: Vec::new(),
                    way_sides: vec![0; ways.len()],
                    way_flags: Vec::new(),
                    car_ways: vec![Default::default(); ways.len()],
                    car_signs: vec![],
                    rider_ways: vec![],
                    car_exits: vec![],
                    as_of: None,
                    ways_read: ways.len(),
                    countries: Default::default(),
                    ways: Ways::for_test(&ways),
                    restrictions: Vec::new(),
                    way_start: Big::copy_of(&start),
                    way_nodes: Big::copy_of(&nodes),
                    node_ids: Big::copy_of(&(0..points.len() as i64).collect::<Vec<_>>()),
                    node_coord: Big::copy_of(&points),
                    node_flags: Big::zeroed(points.len()),
                    str_offsets: vec![0, 0],
                    str_bytes: Vec::new(),
                };
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let path = dir.join(format!("{missing}-{threads}.swmap"));
                let (g, _) = pool.install(|| build_file(ex, Some(&dem), serde_json::json!({}), &path)).unwrap();
                assert_eq!(g.street_context.len(), count - 1);
                assert_eq!(g.context_geom, street_points);
                for &[e, _, _] in g.street_context {
                    let pts: Vec<_> = g.edge_points(e as usize).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
                    let metres: f64 = pts.windows(2).map(|w| haversine(w[0], w[1])).sum();
                    let share = (metres / length.max(1e-9)) as f32;
                    let expected = Climb {
                        up: whole.up * share,
                        down: whole.down * share,
                        ..whole
                    };
                    assert_eq!(bytemuck::bytes_of(&g.edge_climb(e as usize)), bytemuck::bytes_of(&expected));
                }
                let bytes = std::fs::read(&path).unwrap();
                if let Some(previous) = previous.replace(bytes.clone()) {
                    assert_eq!(bytes, previous, "worker count must not change any graph bytes");
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn spatial_way_numbers_follow_first_stretches_and_preserve_unused_ways() {
        let mut edges = [3, 1, 3, 4, 1];
        let mut speeds = [
            graph::RidingSpeed { way: 1, fwd: 7.0, bwd: 8.0 },
            graph::RidingSpeed { way: 3, fwd: 9.0, bwd: 10.0 },
            graph::RidingSpeed { way: 5, fwd: 11.0, bwd: 12.0 },
        ];
        let mut facts = [
            graph::FacilityFacts {
                way: 1,
                against: 0,
                surface: 10,
                ..Default::default()
            },
            graph::FacilityFacts {
                way: 3,
                against: 0,
                surface: 30,
                ..Default::default()
            },
            graph::FacilityFacts {
                way: 3,
                against: 1,
                surface: 31,
                ..Default::default()
            },
            graph::FacilityFacts {
                way: 5,
                against: 1,
                surface: 51,
                ..Default::default()
            },
        ];
        let mut sides = vec![1, 2, 4, 5, 8, 10];
        let mut riders = [3, 0].map(|way| sidewinder_core::rider_ends::RiderWay { way, ..Default::default() });
        let (order, number) = spatial_ways(&mut edges, &mut speeds, &mut facts, &mut riders, &mut sides, 6);
        assert_eq!(riders.map(|r| r.way), [0, 3], "renumbered and sorted with the ways");
        assert_eq!(sides, [5, 2, 8, 1, 4, 10]);
        assert_eq!(facts.map(|f| (f.way, f.against, f.surface)), [(0, 0, 30), (0, 1, 31), (1, 0, 10), (5, 1, 51)]);
        assert_eq!(&*order, [3, 1, 4, 0, 2, 5]);
        assert_eq!(&*number, [3, 1, 4, 0, 2, 5]);
        assert_eq!(edges, [0, 1, 0, 2, 1]);
        assert_eq!(speeds.map(|s| (s.way, s.fwd, s.bwd)), [(0, 9.0, 10.0), (1, 7.0, 8.0), (5, 11.0, 12.0)]);
        assert!(spatial_ways(&mut [], &mut [], &mut [], &mut [], &mut Vec::new(), 0).0.is_empty());
    }

    fn graph(spokes: usize) -> Graph {
        // 0--1--2, with a longer way round 1--3--2. The turn from
        // way 10 (0--1) onto way 20 (1--2) is banned for bikes.
        let mut points = vec![[0, 0], [10_000, 0], [20_000, 0], [10_000, 10_000]];
        let mut ends = vec![[0, 1], [1, 2], [3, 1], [3, 2]];
        for i in 0..spokes {
            ends.push([1, points.len() as u32]);
            points.push([10_000 + i as i32 * 100, -10_000]);
        }
        let tags: &[(&str, &str)] = &[("highway", "residential")];
        let ways: Vec<WayInfo> = (0..ends.len())
            .map(|i| crate::tags::way_info(tags, (i as i64 + 1) * 10, &mut |_| 0).unwrap().0)
            .collect();
        let ex = Extract {
            riding_speeds: Vec::new(),
            facility_facts: Vec::new(),
            way_sides: vec![0; ways.len()],
            way_flags: Vec::new(),
            car_ways: vec![Default::default(); ways.len()],
            car_signs: vec![],
            rider_ways: vec![],
            car_exits: vec![],
            as_of: None,
            ways_read: ways.len(),
            countries: Default::default(),
            ways: Ways::for_test(&ways),
            restrictions: vec![Restriction {
                car_kind: String::new(),
                car_conditional: false,
                kind: "no_straight_on".into(),
                from: 10,
                via: 101,
                via_ways: Vec::new(),
                ambiguous_members: false,
                conditional: false,
                to: 20,
                except: String::new(),
            }],
            way_start: Big::copy_of(&(0..=ends.len() as u32).map(|i| i * 2).collect::<Vec<_>>()),
            way_nodes: Big::copy_of(&ends.into_iter().flatten().collect::<Vec<_>>()),
            node_ids: Big::copy_of(&(100..100 + points.len() as i64).collect::<Vec<_>>()),
            node_coord: Big::copy_of(&points),
            node_flags: Big::zeroed(points.len()),
            str_offsets: vec![0, 0],
            str_bytes: Vec::new(),
        };
        let (g, stats) = build(ex, None).unwrap();
        assert_eq!((stats.restrictions.used, stats.restrictions.skipped(), g.turn_bans.len()), (1, 0, 1));
        g
    }

    fn snap(g: &Graph, way: i64, frac: f64) -> Snap {
        let e = (0..g.n_edges()).find(|&e| g.way_of(e as u32 * 2).osm_id == way).unwrap();
        let (a, b) = (g.coord(g.edge_from(e)), g.coord(g.edge_to(e)));
        Snap {
            edge: e as u32,
            frac,
            point: [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac],
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        }
    }

    fn metric(g: &Graph, foot: bool, turns: bool) -> Metric<'_> {
        Metric::new(
            g,
            Params {
                foot,
                turns,
                rules: if foot { "none" } else { "plain" }.into(),
                u_turn: 0.0,
                ..Default::default()
            },
        )
    }

    #[test]
    fn bikes_avoid_the_turn_walkers_take_it_in_every_cost_branch() {
        for spokes in [0, 14] {
            let g = graph(spokes);
            let (src, dst) = (snap(&g, 10, 0.5), snap(&g, 20, 0.5));
            let [a, b] = g.turn_bans[0];
            assert_eq!(g.node_osm[g.head(a) as usize], 101);
            assert_ne!(g.node_flags[g.head(a) as usize] & u32::from(N_TURN_BAN), 0);
            for foot in [false, true] {
                for turns in [false, true] {
                    let m = metric(&g, foot, turns);
                    let mut costs = Vec::new();
                    m.turns_from(a, &mut costs);
                    for (&de, &cost) in g.out_arcs(g.head(a)).iter().zip(&costs) {
                        assert_eq!(cost, m.turn(a, de));
                    }
                    assert_eq!(m.turn(a, b).is_finite(), foot);
                    let r = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
                    assert_eq!(r.des.windows(2).any(|w| w == [a, b]), foot);
                    assert_eq!(r.des.len(), if foot { 2 } else { 4 });
                    let mut fwd = Tree::new(&g);
                    let mut back = Tree::new(&g);
                    fwd.forward(&g, &m, &src, dst.point, r.weight * 4.0);
                    back.backward(&g, &m, &dst, src.point, r.weight * 4.0);
                    assert!((fwd.to_point(&g, &m, &dst).unwrap().0 - r.weight).abs() < 0.01);
                    assert!((back.from_point(&g, &m, &src).unwrap().0 - r.weight).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn banned_u_turns_obey_the_junction_flag() {
        for spokes in [0, 14] {
            let mut g = graph(spokes);
            let [a, _] = g.turn_bans[0];
            g.turn_bans = vec![[a, a ^ 1]].leak();
            for foot in [false, true] {
                for turns in [false, true] {
                    let m = metric(&g, foot, turns);
                    let mut costs = Vec::new();
                    m.turns_from(a, &mut costs);
                    let i = g.out_arcs(g.head(a)).iter().position(|&b| b == a ^ 1).unwrap();
                    assert_eq!(costs[i].is_finite(), foot);
                    assert_eq!(m.turn(a, a ^ 1).is_finite(), foot);
                }
            }
            let mut flags = g.node_flags.to_vec();
            flags[g.head(a) as usize] &= !u32::from(N_TURN_BAN);
            g.node_flags = flags.leak();
            let m = metric(&g, false, true);
            let mut costs = Vec::new();
            m.turns_from(a, &mut costs);
            assert!(costs.iter().all(|c| c.is_finite()));
            assert!(m.turn(a, a ^ 1).is_finite(), "unmarked junctions do not read the bans");
        }
    }

    #[test]
    fn sparse_way_flags_survive_spatial_remapping_and_round_trip() {
        use sidewinder_core::graph::{FORMAT, FORMAT_V5, WF_BUS_BIKE, WF_CAR_FREE};
        let points = vec![[0, 0], [10_000, 0], [20_000, 0], [30_000, 0]];
        let ends = [[0, 1], [1, 2], [2, 3]];
        let tags_norm: &[(&str, &str)] = &[("highway", "residential")];
        let tags_mall: &[(&str, &str)] = &[("highway", "living_street"), ("bicycle", "designated"), ("motor_vehicle", "no"), ("bus", "yes")];
        let ways: Vec<WayInfo> = [tags_norm, tags_mall, tags_norm]
            .into_iter()
            .enumerate()
            .map(|(i, t)| crate::tags::way_info(t, (i as i64 + 1) * 100, &mut |_| 0).unwrap().0)
            .collect();
        let dir = std::env::temp_dir().join(format!("sidewinder-way-flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for format in [FORMAT, FORMAT_V5] {
            let ex = Extract {
                riding_speeds: Vec::new(),
                facility_facts: Vec::new(),
                way_sides: vec![0; ways.len()],
                way_flags: vec![(1, WF_CAR_FREE | WF_BUS_BIKE)],
                car_ways: vec![Default::default(); ways.len()],
                car_signs: vec![],
                rider_ways: vec![],
                car_exits: vec![],
                as_of: None,
                ways_read: ways.len(),
                countries: Default::default(),
                ways: Ways::for_test(&ways),
                restrictions: Vec::new(),
                way_start: Big::copy_of(&(0..=ends.len() as u32).map(|i| i * 2).collect::<Vec<_>>()),
                way_nodes: Big::copy_of(&ends.iter().copied().flatten().collect::<Vec<_>>()),
                node_ids: Big::copy_of(&(1..=points.len() as i64).collect::<Vec<_>>()),
                node_coord: Big::copy_of(&points),
                node_flags: Big::zeroed(points.len()),
                str_offsets: vec![0, 0],
                str_bytes: Vec::new(),
            };
            let path = dir.join(format!("flags-v{format}.swmap"));
            let (built, _) = build_file_with_format(ex, None, serde_json::json!({}), &[], &[], &path, format).unwrap();
            let loaded = sidewinder_core::graph::load(&path).unwrap();
            for g in [&built, &loaded] {
                assert_eq!(g.way_flags.len(), g.n_ways());
                for e in 0..g.n_edges() as u32 {
                    let de = e * 2;
                    let expected = if g.way_of(de).osm_id == 200 { WF_CAR_FREE | WF_BUS_BIKE } else { 0 };
                    assert_eq!(g.way_flags_of_de(de), expected, "v{format} osm_id {}", g.way_of(de).osm_id);
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
