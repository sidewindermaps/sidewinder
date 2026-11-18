//! Landmarks (ALT), for long trips: a better estimate of the cost still to go
//! than the straight line.
//!
//! From a handful of junctions around the map's edge, the cost to and from
//! every junction is worked out once, per profile. By the triangle inequality,
//! d(L, t) - d(L, v) and d(v, L) - d(t, L) never overestimate the cost from v
//! to t. Unlike the straight line, they know where the rivers and the busy
//! roads are.
//!
//! The costs leave out turns, including bans (which only ever raise costs),
//! and are kept in 16 bits per junction and landmark, rounded so that a bound
//! stays a bound. They live in a file beside the graph (`<graph>.alt`), a set
//! per model, each with the model it was worked out under. A rider's settings can make some
//! stretches cheaper than their profile makes them, so with settings the bound
//! is divided by the most they can lower a cost (`cost::modifier_factor_max`).
//!
//! The bench-only clipped potentials below can include turns. They store a
//! min/max envelope of turn states and are deliberately excluded from `pick`;
//! the ordinary stretch-only compatibility rules do not apply to them.

use crate::cost::{self, Metric, Params};
use crate::graph::Graph;
use crate::landmark_tiles;
use crate::sections;
use anyhow::{Context, Result, bail};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_COUNT: usize = 16;
pub const EXPLORE_COUNT: usize = 12;
/// Direct's continental set beside tiled Calm (L03): 8 settle as little as 16.
pub const DIRECT_COUNT: usize = 8;
/// The car's continental set (#91, docs/DRIVING.md section 3). Its `rules`
/// ("car") match no bike or walk model, in this binary or an older one, so
/// no rider ever picks it; it needs no new stamp or weights version.
pub const CAR_COUNT: usize = 8;
/// Experimental alternative to geographic sectors, selected only by the bench.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Geographic,
    Farthest,
    Coverage,
}
/// Landmarks used for one search: the ones that bound its start best.
const ACTIVE: usize = 4;
pub const MAGIC: &[u8; 8] = b"BYWAYL02";
/// Continental sets and tiled catalogs (historical notes).
pub const MAGIC3: &[u8; 8] = b"BYWAYL03";
/// Unreachable, from or to the landmark.
pub(crate) const FAR: u16 = u16::MAX;

/// The file beside a graph that holds its landmarks.
pub fn path_for(graph: &Path) -> PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".alt");
    PathBuf::from(p)
}

/// One model's landmarks over one graph.
pub struct Landmarks {
    /// The model they were worked out under, without a rider's settings.
    pub params: Params,
    /// Loaded on a map whose areas predate #128 (no sight grades, and
    /// Explore reads the extract's vibrant bit): its costs don't depend on
    /// `sight_factor` or `places_vibrant`, so a set made under any of them
    /// bounds every other exactly. True for every map until its areas are
    /// rebuilt in format 2.
    pub plain_areas: bool,
    pub nodes: Vec<u32>,
    count: usize,
    /// Per landmark: what a unit of a cost from it, and to it, is worth.
    scale_from: Vec<f32>,
    scale_to: Vec<f32>,
    /// Junction by junction, floor(d(L, v) / scale) for each landmark, then
    /// floor(d(v, L) / scale): [v * 2 * count + l] and [v * 2 * count + count + l].
    /// 16 landmarks use one 64-byte cache line per junction.
    costs: &'static [u16],
}

#[derive(Clone, Copy, PartialEq)]
struct Item(f64, u32);
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.partial_cmp(&self.0).unwrap_or(Ordering::Equal)
    }
}

/// The cost from `start` to every junction (or, `backward`, from every
/// junction to it) over the directions the model allows, without turns.
/// Accumulate the f32 stretch weights in f64: f32 path sums can overestimate
/// by more than the quantized bound's one-unit allowance on long chains.
pub(crate) fn costs(g: &Graph, m: &Metric, start: u32, backward: bool) -> Vec<f64> {
    let mut d = vec![f64::INFINITY; g.n_nodes()];
    let mut heap = BinaryHeap::new();
    d[start as usize] = 0.0;
    heap.push(Item(0.0, start));
    while let Some(Item(dv, v)) = heap.pop() {
        if dv > d[v as usize] {
            continue;
        }
        for &out in g.out_arcs(v) {
            // Backward, the direction that arrives at v along the same stretch.
            let arc = if backward { out ^ 1 } else { out };
            let w = m.weight(arc);
            if !w.is_finite() {
                continue;
            }
            let u = g.head(out);
            let nd = dv + f64::from(w);
            if nd < d[u as usize] {
                d[u as usize] = nd;
                heap.push(Item(nd, u));
            }
        }
    }
    d
}

/// Costs in 16 bits, rounded down, and what a unit is worth.
type Quantized = (f32, Vec<u16>);

/// Costs in 16 bits, rounded down, with what a unit is worth.
fn quantize(d: &[f64]) -> Quantized {
    let max = d.iter().copied().filter(|x| x.is_finite()).fold(0.0f64, f64::max);
    let scale = ((max / f64::from(FAR - 1)) as f32).max(1e-3);
    let q = d
        .iter()
        .map(|&x| {
            if x.is_finite() {
                ((x / f64::from(scale)).floor() as u32).min(u32::from(FAR - 1)) as u16
            } else {
                FAR
            }
        })
        .collect();
    (scale, q)
}

/// The searches from the junction that stands for the map's middle: tried
/// nearest the centre first, then every doubling in that order, the first
/// that reaches (and is reached from) half the candidates, or else the one
/// that reaches most. The nearest junction alone can sit on a road cut off
/// from the rest (the Mojave, for California with its neighbours), leaving
/// only a handful of landmarks.
pub(crate) fn connected_middle<T>(sorted: &[u32], mut search: impl FnMut(u32) -> (T, usize)) -> Option<T> {
    let mut best: Option<(usize, T)> = None;
    let mut i = 0usize;
    while i < sorted.len() {
        let (found, reach) = search(sorted[i]);
        if best.as_ref().is_none_or(|(r, _)| reach > *r) {
            best = Some((reach, found));
        }
        if reach * 2 >= sorted.len() {
            break;
        }
        i = if i == 0 { 1 } else { i * 2 };
    }
    best.map(|(_, found)| found)
}

/// `count` landmarks from the sectors' farthest junctions, evenly spaced
/// round them; an empty sector gives way to the next one with a junction.
pub(crate) fn spread(best: &[(f64, u32)], count: usize) -> Vec<u32> {
    let sectors = best.len();
    let mut out: Vec<u32> = Vec::with_capacity(count);
    for i in 0..count {
        let start = i * sectors / count;
        if let Some(v) = (0..sectors)
            .map(|j| best[(start + j) % sectors].1)
            .find(|&v| v != u32::MAX && !out.contains(&v))
        {
            out.push(v);
        }
    }
    out
}

/// Junctions around the edge of the main network, reachable both ways from
/// its middle. Smaller sets keep evenly spaced sectors from the same 16,
/// so asking for fewer doesn't move all the remaining landmarks.
fn choose(g: &Graph, m: &Metric, count: usize) -> Vec<u32> {
    let sectors = count.max(DEFAULT_COUNT);
    let n = g.n_nodes();
    if n == 0 {
        return Vec::new();
    }
    let origin = g.coord(0)[0];
    let (mut cx, mut cy) = (0.0f64, 0.0f64);
    for v in 0..n {
        let c = g.coord(v as u32);
        (cx, cy) = (cx + crate::geo::unwrap_longitude(origin, c[0]), cy + c[1]);
    }
    (cx, cy) = (cx / n as f64, cy / n as f64);
    let k = cy.to_radians().cos();
    let off = |v: u32| {
        let c = g.coord(v);
        (crate::geo::longitude_delta(cx, c[0]) * k, c[1] - cy)
    };
    let mut near: Vec<u32> = (0..n as u32).filter(|&v| g.out_arcs(v).iter().any(|&a| m.usable(a))).collect();
    near.sort_by(|&a, &b| {
        let (da, db) = (off(a), off(b));
        (da.0.hypot(da.1)).partial_cmp(&db.0.hypot(db.1)).unwrap_or(Ordering::Equal)
    });
    let Some((out, back)) = connected_middle(&near, |middle| {
        let (out, back) = rayon::join(|| costs(g, m, middle, false), || costs(g, m, middle, true));
        let reach = out.iter().zip(&back).filter(|(a, b)| a.is_finite() && b.is_finite()).count();
        ((out, back), reach)
    }) else {
        return Vec::new();
    };
    let mut best: Vec<(f64, u32)> = vec![(-1.0, u32::MAX); sectors];
    for v in 0..n as u32 {
        if !(out[v as usize].is_finite() && back[v as usize].is_finite()) {
            continue;
        }
        let (dx, dy) = off(v);
        let sector = (((dy.atan2(dx) + std::f64::consts::PI) / std::f64::consts::TAU * sectors as f64) as usize).min(sectors - 1);
        let r = dx.hypot(dy);
        if r > best[sector].0 {
            best[sector] = (r, v);
        }
    }
    spread(&best, count)
}

/// Farthest-first in route cost. Each next point maximises its least cost
/// to or from an existing landmark, within the seed's two-way component.
/// Selection searches are deliberately separate from the measured writer.
fn choose_farthest(g: &Graph, m: &Metric, count: usize) -> Vec<u32> {
    let Some(&seed) = choose(g, m, 1).first() else { return Vec::new() };
    let mut nearest = vec![f64::INFINITY; g.n_nodes()];
    let mut nodes = Vec::new();
    let mut node = seed;
    for i in 0..count {
        nodes.push(node);
        let (from, to) = rayon::join(|| costs(g, m, node, false), || costs(g, m, node, true));
        for v in 0..g.n_nodes() {
            if i == 0 && !(from[v].is_finite() && to[v].is_finite()) {
                nearest[v] = -1.0;
            } else {
                nearest[v] = nearest[v].min(from[v].min(to[v]));
            }
        }
        let Some((v, &distance)) = nearest.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0))) else {
            break;
        };
        if distance <= 0.0 {
            break;
        }
        node = v as u32;
    }
    nodes
}

/// Sampled coverage: add the point with the largest gap between its true
/// cost from a rotating root and the bound supplied by existing landmarks.
/// Keep only sampled distances, so selection needs no full table in RAM.
fn choose_coverage(g: &Graph, m: &Metric, count: usize) -> Vec<u32> {
    let Some(&seed) = choose(g, m, 1).first() else { return Vec::new() };
    let (from, to) = rayon::join(|| costs(g, m, seed, false), || costs(g, m, seed, true));
    let reachable: Vec<_> = (0..g.n_nodes() as u32)
        .filter(|&v| from[v as usize].is_finite() && to[v as usize].is_finite())
        .collect();
    let sample: Vec<_> = (0..reachable.len().min(2048))
        .map(|i| reachable[i * reachable.len() / reachable.len().min(2048)])
        .collect();
    if sample.is_empty() {
        return vec![seed];
    }
    let sampled = |d: &[f64]| sample.iter().map(|&v| d[v as usize]).collect::<Vec<_>>();
    let mut tables = vec![(sampled(&from), sampled(&to))];
    drop((from, to, reachable));
    let mut nodes = vec![seed];
    for i in 1..count {
        let root = i * 7919 % sample.len();
        let actual = costs(g, m, sample[root], false);
        let next = sample.iter().enumerate().filter(|(_, v)| !nodes.contains(v)).max_by(|&(a, &va), &(b, &vb)| {
            let gap = |j: usize, v: u32| {
                let bound = tables.iter().fold(0.0f64, |best, (f, t)| best.max(f[j] - f[root]).max(t[root] - t[j]));
                actual[v as usize] - bound
            };
            gap(a, va).total_cmp(&gap(b, vb)).then_with(|| b.cmp(&a))
        });
        let Some((_, &node)) = next else { break };
        nodes.push(node);
        drop(actual);
        let (from, to) = rayon::join(|| costs(g, m, node, false), || costs(g, m, node, true));
        tables.push((sampled(&from), sampled(&to)));
    }
    nodes
}

/// Writes one profile at a time, with only two full searches in memory.
/// The finished file replaces the old one only after all profiles are ready.
pub struct Builder {
    path: PathBuf,
    temporary: PathBuf,
    writer: sections::Writer,
    index: Vec<serde_json::Value>,
    /// L03 only: each tiled model's catalog, and the file's stamp.
    tiles: Option<Vec<serde_json::Value>>,
    stamp: serde_json::Value,
    /// L03 only: the rider sets and tiles were worked out on the opened
    /// network (#92), recorded beside the stamp, which older readers ignore.
    rider_ends: bool,
}

impl Builder {
    /// An L02 file of continental sets, one section each.
    pub fn new(path: &Path, models: usize) -> Result<Self> {
        Self::create(path, MAGIC, models, None)
    }

    /// An L03 file (historical notes): continental sets and tiled
    /// catalogs, `sections` data sections in all (one a continental set,
    /// three a tile; the catalog count gives the number before writing).
    pub fn new_l03(path: &Path, sections: usize, stamp: serde_json::Value) -> Result<Self> {
        let mut b = Self::create(path, MAGIC3, sections, Some(Vec::new()))?;
        b.stamp = stamp;
        Ok(b)
    }

    fn create(path: &Path, magic: &[u8; 8], sections: usize, tiles: Option<Vec<serde_json::Value>>) -> Result<Self> {
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(format!(".{}.tmp", std::process::id()));
        let temporary = PathBuf::from(temporary);
        let writer = sections::Writer::new(&temporary, magic, sections + 1)?;
        Ok(Self {
            path: path.to_owned(),
            temporary,
            writer,
            index: Vec::new(),
            tiles,
            stamp: serde_json::Value::Null,
            rider_ends: false,
        })
    }

    /// Record that the rider sets and tiles are worked out on the opened
    /// network (#92, `rider_ends::RULES`). Outside the stamp: an older binary
    /// keeps accepting the file, and its bounds hold for today's network.
    pub fn mark_rider_ends(&mut self) {
        self.rider_ends = true;
    }

    /// A model's tiles (L03 only): every tile's three sections reserved
    /// first, then the tables worked out by `workers` at a time, each written
    /// to its own sections as it finishes. With a memory admission budget,
    /// set `serial_placement` to keep nested joins from starting extra tiles.
    /// Returns the tiles written.
    pub fn add_tiles(&mut self, g: &Graph, m: &Metric, plan: &landmark_tiles::Plan, workers: usize, serial_placement: bool) -> Result<usize> {
        use rayon::prelude::*;
        let Some(done) = self.tiles.as_ref().map(Vec::len) else {
            bail!("tiles need an L03 file")
        };
        let mut places = Vec::with_capacity(plan.keys.len());
        for i in 0..plan.keys.len() {
            let (bits, ranks, rows) = plan.section_sizes(i);
            let n = format!("{done}.{i}");
            places.push((
                (format!("tb{n}"), self.writer.reserve(&format!("tb{n}"), bits)?, bits),
                (format!("tr{n}"), self.writer.reserve(&format!("tr{n}"), ranks)?, ranks),
                (format!("tc{n}"), self.writer.reserve(&format!("tc{n}"), rows)?, rows),
            ));
        }
        let file = self.writer.file();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(workers.max(1)).build()?;
        let started = std::time::Instant::now();
        let entries: Vec<serde_json::Value> = pool.install(|| {
            (0..plan.keys.len())
                .into_par_iter()
                .map(|i| -> Result<serde_json::Value> {
                    let members = &plan.members[i];
                    let (nodes, scale, rows) = landmark_tiles::build_table(g, m, plan.grid, members, landmark_tiles::COUNT, serial_placement);
                    let (bits, ranks) = landmark_tiles::Index::build(members);
                    let ((bn, bo, bl), (rn, ro, rl), (cn, co, cl)) = &places[i];
                    // SAFETY: every section was reserved before any is mapped, so
                    // the file no longer grows, and each tile maps only its own.
                    let put = |off: u64, len: u64, bytes: &[u8]| -> Result<()> {
                        if len > 0 {
                            let mut map = unsafe { memmap2::MmapOptions::new().offset(off).len(len as usize).map_mut(file)? };
                            map[..bytes.len()].copy_from_slice(bytes);
                            map.flush()?;
                        }
                        Ok(())
                    };
                    put(*bo, *bl, bytemuck::cast_slice(&bits))?;
                    put(*ro, *rl, bytemuck::cast_slice(&ranks))?;
                    put(*co, *cl, bytemuck::cast_slice(&rows))?;
                    eprintln!(
                        "tile {:?}: {} junctions, {} landmarks, {:.1} MB, {:.0?} in",
                        plan.keys[i],
                        members.len(),
                        nodes.len(),
                        (bl + rl + cl) as f64 / 1e6,
                        started.elapsed()
                    );
                    Ok(serde_json::json!({
                        "key": plan.keys[i], "start": members.first().copied().unwrap_or(0), "members": members.len(),
                        "nodes": nodes, "scale": scale, "bits": bn, "ranks": rn, "rows": cn,
                    }))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let written = entries.len();
        if let Some(t) = self.tiles.as_mut() {
            t.push(serde_json::json!({ "params": m.p, "grid": plan.grid, "tables": entries }));
        }
        Ok(written)
    }

    pub fn add(&mut self, g: &Graph, m: &Metric, count: usize) -> Result<usize> {
        self.add_selected(g, m, count, Selection::Geographic)
    }

    pub fn add_selected(&mut self, g: &Graph, m: &Metric, count: usize, selection: Selection) -> Result<usize> {
        if count == 0 {
            bail!("landmark count must be positive");
        }
        let nodes = match selection {
            Selection::Geographic => choose(g, m, count),
            Selection::Farthest => choose_farthest(g, m, count),
            Selection::Coverage => choose_coverage(g, m, count),
        };
        let count = nodes.len();
        let len = g
            .n_nodes()
            .checked_mul(count)
            .and_then(|n| n.checked_mul(4))
            .context("landmark table too large")?;
        let off = self.writer.reserve(&format!("costs{}", self.index.len()), len as u64)?;
        let mut scale_from = Vec::new();
        let mut scale_to = Vec::new();
        if len > 0 {
            // Only this profile is mapped. Flush and unmap it before the next one,
            // so completed costs can be reclaimed under the rebuild's memory cap.
            // SAFETY: this new section is owned by the builder alone. Its map
            // is dropped before the file is resized for another section.
            let mut map = unsafe { memmap2::MmapOptions::new().offset(off).len(len).map_mut(self.writer.file())? };
            let table: &mut [u16] = bytemuck::cast_slice_mut(&mut map);
            for (l, &node) in nodes.iter().enumerate() {
                let ((sf, from), (st, to)) = rayon::join(|| quantize(&costs(g, m, node, false)), || quantize(&costs(g, m, node, true)));
                for v in 0..g.n_nodes() {
                    table[v * 2 * count + l] = from[v];
                    table[v * 2 * count + count + l] = to[v];
                }
                scale_from.push(sf);
                scale_to.push(st);
            }
            map.flush()?;
        }
        self.index.push(serde_json::json!({
            "params": m.p, "nodes": nodes, "scale_from": scale_from, "scale_to": scale_to
        }));
        Ok(count)
    }

    pub fn finish(mut self) -> Result<u64> {
        let index = match &self.tiles {
            Some(tiles) => {
                let mut index = serde_json::json!({ "format": 3, "stamp": self.stamp, "sets": self.index, "tiles": tiles });
                if self.rider_ends {
                    index["rider_ends"] = serde_json::json!({ "rules": crate::rider_ends::RULES });
                }
                serde_json::to_vec(&index)?
            }
            None => serde_json::to_vec(&self.index)?,
        };
        self.writer.write("index", &index)?;
        let bytes = self.writer.finish()?;
        std::fs::rename(&self.temporary, &self.path)?;
        Ok(bytes)
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temporary);
    }
}

/// What an L03 file is stamped with, and checked against when it's read: the
/// graph (its build time and sizes) and the map areas it was loaded with, by
/// content (walks' area costs enter the weights, and areas can be rebuilt
/// for the same graph). A mismatched file is rejected, never used as a
/// looser bound: a stale table can overestimate.
pub fn stamp_of(g: &Graph) -> serde_json::Value {
    // FNV-1a over the area flags, eight bytes at a time.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for chunk in g.edge_area.chunks(8) {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        hash = (hash ^ u64::from_le_bytes(word)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut stamp = serde_json::json!({
        "weights": crate::cost::WEIGHTS_VERSION,
        "graph": { "built_at": g.meta()["built_at_unix"], "nodes": g.n_nodes(), "edges": g.n_edges() },
        "areas": { "edges": g.edge_area.len(), "hash": format!("{hash:016x}") },
    });
    // An older binary can load this map but ignores its facility section.
    // Its tables may overestimate once the facility is faster than the road.
    // Keep old maps' stamps exactly as before; fingerprint only nonempty facts.
    // way_sides needs the same fingerprint if a model with landmarks ever
    // reads it. No walking model has landmarks or reads these facts today.
    if !g.facility_facts.is_empty() {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for &b in bytemuck::cast_slice::<_, u8>(g.facility_facts) {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        stamp["facility_facts"] = serde_json::json!({"rules": 1, "hash": format!("{hash:016x}")});
    }
    stamp
}

/// Older weights versions whose files still bound this binary's models, for
/// the models they name: versions 4/5 (#45) only raised the weights of models
/// whose `Params` it left alone, on maps built before it. What it lowered
/// sits behind a new `Params` field (Calm's `protected_as_cycleway`), which
/// no older set or catalog names, and in maps built since (`INFRA_TRACK_HELD`),
/// whose stamps differ anyway.
/// Version 4 is excluded: the review restored Alleycat's held-track bonus,
/// lowering its weights on maps that already carry that bit.
/// Version 6 only adds median-link crossing costs (#43), so 5 still bounds.
/// Version 7 adds busy junctions and raises Calm costs; 6 still bounds.
/// Version 8's cheaper surfaces live in maps built since, whose stamps differ;
/// on older maps it only refuses some pushes (#55), so 7 still bounds.
/// Version 9's sidewalks only change rebuilt maps, whose stamps differ.
/// Crossing-way signals lower walking turn costs on existing maps: old
/// continental sets omit those costs, and affected old walking catalogs
/// are skipped in load_all. All other old catalogs still bound, including 8.
/// Version 10 changes only levels stored in maps built since (#73), so 9 still
/// bounds older maps.
/// Version 10 also grades busy riding by lowering priority only; 9 still bounds.
/// Version 11 lowers bike turns and Local/Explore walking stretches (#76),
/// and turns near the date line (#77). load_all excludes affected tiles and
/// walking sets before model selection.
// These versions may lend unaffected sets/catalogs; this is not blanket
// acceptance. load_all filters stretch and turn reductions separately.
const BOUNDING_WEIGHTS: &[u32] = &[3, 5, 6, 7, 8, 9, 10];

fn lowered_walk_approach(p: &Params) -> bool {
    p.foot && matches!(p.rules.as_str(), "local-walk" | "explore-walk")
}

fn lowered_signal_turn(p: &Params) -> bool {
    p.turns
        && (p.cross_busy_light < p.cross_busy
            || p.cross_moderate > 0.0
            || p.left_across_busy_light < p.left_across_busy
            || (!p.foot && p.through_busy_light < p.through_busy))
}

/// Whether a file's stamp is this graph's: its weights version, or one that
/// still bounds it.
fn stamp_fits(stamp: &serde_json::Value, g: &Graph) -> bool {
    let own = stamp_of(g);
    if *stamp == own {
        return true;
    }
    let older = stamp["weights"].as_u64().is_some_and(|v| BOUNDING_WEIGHTS.iter().any(|&b| u64::from(b) == v));
    let mut as_own = stamp.clone();
    as_own["weights"] = own["weights"].clone();
    older && as_own == own
}

/// Every continental set of landmarks in a file, checked against the graph.
pub fn load(path: &Path, g: &Graph) -> Result<Vec<Arc<Landmarks>>> {
    Ok(load_all(path, g)?.sets)
}

/// What a landmarks file holds: continental sets (L02 and L03) and tiled
/// catalogs (L03), with the file's stamp.
pub struct Loaded {
    /// The validated file layout, for diagnostics (L02 or L03).
    pub format: &'static str,
    pub sets: Vec<Arc<Landmarks>>,
    pub tiles: Vec<Arc<landmark_tiles::Catalog>>,
    pub stamp: serde_json::Value,
    /// The private-street rule the rider sets and tiles were worked out
    /// under, when they were worked out on the opened network (#92).
    pub rider_ends: Option<u64>,
}

/// Every set and catalog in a file, checked against the graph.
pub fn load_all(path: &Path, g: &Graph) -> Result<Loaded> {
    let (secs, l03) = match sections::read(path, MAGIC3) {
        Ok(secs) => (secs, true),
        Err(_) => (sections::read(path, MAGIC)?, false),
    };
    let raw: serde_json::Value = serde_json::from_slice(secs.get("index").context("no index")?)?;
    if (l03 && !stamp_fits(&raw["stamp"], g)) || (!l03 && !g.facility_facts.is_empty()) {
        bail!(
            "{} was worked out for another graph or other map areas; run `sidewinder landmarks` again",
            path.display()
        );
    }
    let rider_ends = if l03 { raw["rider_ends"]["rules"].as_u64() } else { None };
    let (index, catalogs, stamp): (Vec<serde_json::Value>, Vec<serde_json::Value>, serde_json::Value) = if l03 {
        (
            serde_json::from_value(raw["sets"].clone())?,
            serde_json::from_value(raw["tiles"].clone())?,
            raw["stamp"].clone(),
        )
    } else {
        (serde_json::from_value(raw)?, Vec::new(), serde_json::Value::Null)
    };
    let plain_areas = g.explore_vibrant == crate::graph::AREA_VIBRANT && !g.edge_area.iter().any(|&a| a & crate::graph::AREA_SIGHT != 0);
    let mut tiles_out = Vec::new();
    let old_seam_turns = stamp["weights"].as_u64().is_some_and(|v| v < 11) && !catalogs.is_empty() && g.longitude_span() > 180.0;
    for c in &catalogs {
        let params: Params = serde_json::from_value(c["params"].clone())?;
        // #77 can find signals/stops across the seam on the same map, lowering
        // turn costs. Continental sets omit turns; old turn-aware tiles may
        // overestimate. Keep ordinary maps' catalogs, and turn-free catalogs.
        if old_seam_turns && params.turns {
            continue;
        }
        // Before weights 9, a crossing way's own signals were ignored on
        // foot. Its cheaper turns can invalidate these catalogs even when
        // Params still match. Keep unaffected models, and accept walking
        // catalogs again once rebuilt under the current crossing rule.
        if stamp["weights"].as_u64().is_some_and(|v| v < 9)
            && params.foot
            && params.turns
            && (params.cross_busy != params.cross_busy_light || params.cross_moderate != 0.0 || params.left_across_busy != params.left_across_busy_light)
        {
            continue;
        }
        // #76 lowers walking stretches as well as bike turns. A tile
        // includes both; no affected pre-11 catalog is a valid bound.
        if stamp["weights"].as_u64().is_some_and(|v| v < 11) && (lowered_walk_approach(&params) || (!params.foot && lowered_signal_turn(&params))) {
            continue;
        }
        let grid: landmark_tiles::Grid = serde_json::from_value(c["grid"].clone())?;
        let mut tables = Vec::new();
        for t in c["tables"].as_array().context("no tables")? {
            let nodes: Vec<u32> = serde_json::from_value(t["nodes"].clone())?;
            if nodes.is_empty() {
                continue;
            }
            let key: landmark_tiles::Key = serde_json::from_value(t["key"].clone())?;
            let start: u32 = serde_json::from_value(t["start"].clone())?;
            let members: usize = serde_json::from_value(t["members"].clone())?;
            let scale: f32 = serde_json::from_value(t["scale"].clone())?;
            let section = |name: &serde_json::Value| -> Result<&'static [u8]> {
                let name = name.as_str().context("section name")?;
                secs.get(name).copied().with_context(|| format!("missing section {name}"))
            };
            let bits: &'static [u64] = bytemuck::try_cast_slice(section(&t["bits"])?).map_err(|e| anyhow::anyhow!("tile bits: {e}"))?;
            let ranks: &'static [u32] = bytemuck::try_cast_slice(section(&t["ranks"])?).map_err(|e| anyhow::anyhow!("tile ranks: {e}"))?;
            let rows: &'static [u16] = bytemuck::try_cast_slice(section(&t["rows"])?).map_err(|e| anyhow::anyhow!("tile rows: {e}"))?;
            // A rank is an offset into rows, not just metadata. Check its
            // value before any request can use the memory-mapped table.
            let mut rank = 0usize;
            let ranks_valid = ranks.len() == bits.len().div_ceil(8)
                && bits.chunks(8).zip(ranks).all(|(chunk, &stored)| {
                    let valid = stored as usize == rank;
                    rank += chunk.iter().map(|w| w.count_ones() as usize).sum::<usize>();
                    valid
                });
            let set: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
            let row_len = members.checked_mul(2).and_then(|n| n.checked_mul(nodes.len()));
            if set != members
                || row_len.is_none_or(|n| rows.len() < n)
                || !ranks_valid
                || !(scale.is_finite() && scale > 0.0)
                || nodes.iter().any(|&v| v as usize >= g.n_nodes())
                || start as usize + bits.len() * 64 > g.n_nodes() + 64
            {
                bail!("invalid tile {key:?} in {}; run `sidewinder landmarks` again", path.display());
            }
            tables.push(landmark_tiles::Table::new(
                key,
                nodes,
                scale,
                landmark_tiles::Index::new(start, bits, ranks),
                &rows[..row_len.context("tile rows too large")?],
            ));
        }
        tiles_out.push(Arc::new(landmark_tiles::Catalog::new(params, grid, tables)));
    }
    let mut out = Vec::new();
    for (i, entry) in index.iter().enumerate() {
        let params: Params = serde_json::from_value(entry["params"].clone())?;
        // Continental bounds omit turns, but Local/Explore's approach
        // stretches got cheaper too. Unstamped L02 sets cannot prove they
        // use the new rule, so refuse those walking sets as well.
        if stamp["weights"].as_u64().is_none_or(|v| v < 11) && lowered_walk_approach(&params) {
            continue;
        }
        let nodes: Vec<u32> = serde_json::from_value(entry["nodes"].clone())?;
        let scale_from: Vec<f32> = serde_json::from_value(entry["scale_from"].clone())?;
        let scale_to: Vec<f32> = serde_json::from_value(entry["scale_to"].clone())?;
        let costs: &'static [u16] =
            bytemuck::try_cast_slice(secs.get(&format!("costs{i}")).context("missing costs")?).map_err(|e| anyhow::anyhow!("invalid landmark costs: {e}"))?;
        let count = nodes.len();
        if scale_from.len() != count
            || scale_to.len() != count
            || scale_from.iter().chain(&scale_to).any(|s| !s.is_finite() || *s <= 0.0)
            || nodes.iter().any(|&v| v as usize >= g.n_nodes())
        {
            bail!("invalid landmark index; run `sidewinder landmarks` again");
        }
        if costs.len() != g.n_nodes() * 2 * count {
            bail!("{} was worked out for another graph; run `sidewinder landmarks` again", path.display());
        }
        out.push(Arc::new(Landmarks {
            params,
            plain_areas,
            nodes,
            count,
            scale_from,
            scale_to,
            costs,
        }));
    }
    Ok(Loaded {
        format: if l03 { "L03" } else { "L02" },
        sets: out,
        tiles: tiles_out,
        stamp,
        rider_ends,
    })
}

/// The private-street rule a landmarks file was worked out under (#92), read
/// from its index alone; None for a file without the mark or that can't be read.
pub fn rider_ends_mark(path: &Path) -> Option<u64> {
    let secs = sections::read(path, MAGIC3).ok()?;
    let raw: serde_json::Value = serde_json::from_slice(secs.get("index")?).ok()?;
    raw["rider_ends"]["rules"].as_u64()
}

/// Only stretch weights enter landmark bounds. Turn costs may change freely;
/// lowering busy or moderate priority or busy grade, or raising distance
/// influence, preserves an older bound by raising weights.
pub fn pick(sets: &[Arc<Landmarks>], p: &Params) -> Option<(Arc<Landmarks>, f32)> {
    if [
        p.right,
        p.left,
        p.sharp_extra,
        p.u_turn,
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.through_busy,
        p.through_busy_light,
    ]
    .iter()
    .any(|v| v.is_nan() || *v < 0.0)
    {
        return None;
    }
    // Alleycat needs its own stretch weights: other profiles' bounds can
    // overestimate its shortcuts. No Alleycat table is built by default.
    let plain = cost::profile_only(p);
    // A compatible old set is a fallback, even when it precedes the own set
    // in the file. Otherwise fit could say "own" while search used "weaker".
    sets.iter()
        .find(|l| serde_json::to_value(landmark_weights(&l.params)).ok() == serde_json::to_value(wanted(l, &plain)).ok())
        .or_else(|| {
            sets.iter().find(|l| {
                let mut want = wanted(l, &plain);
                if want.busy_grade > 0.0 && want.busy_grade <= l.params.busy_grade && l.params.busy_grade <= 1.0 {
                    want.busy_grade = l.params.busy_grade;
                }
                if want.moderate_factor >= 0.0 && want.moderate_factor <= l.params.moderate_factor {
                    want.moderate_factor = l.params.moderate_factor;
                }
                // A lower busy factor only makes busy riding dearer: 1.5.0's
                // Explore (0.8) keeps the sets made for its 1.0 (#217).
                if want.busy_factor >= 0.0 && want.busy_factor <= l.params.busy_factor {
                    want.busy_factor = l.params.busy_factor;
                }
                if want.distance_influence >= l.params.distance_influence {
                    want.distance_influence = l.params.distance_influence;
                }
                serde_json::to_value(landmark_weights(&l.params)).ok() == serde_json::to_value(want).ok()
            })
        })
        .map(|l| (l.clone(), cost::modifier_factor_max(p)))
}

/// How the set `pick` chooses fits a model, for the server's log: "own" when
/// it was worked out under the model's own weights, "weaker" when it was
/// worked out under cheaper ones (an older model: a valid bound, but a looser
/// one, and slower long trips), and "none".
pub fn fit(sets: &[Arc<Landmarks>], p: &Params) -> &'static str {
    let Some((selected, _)) = pick(sets, p) else { return "none" };
    let want = serde_json::to_value(wanted(&selected, &cost::profile_only(p))).ok();
    if serde_json::to_value(landmark_weights(&selected.params)).ok() == want {
        "own"
    } else {
        "weaker"
    }
}

/// The weights a set must have been worked out under to bound `plain`
/// exactly. On a map whose areas predate #128 (format 1: no sight grades,
/// no vibrant bit of Explore's own) neither the sight factor nor
/// `places_vibrant` changes a cost, so the set's own are taken: 0.36.0's
/// Explore keeps the old sets until the map's areas and landmarks are
/// rebuilt together.
fn wanted(l: &Landmarks, plain: &Params) -> Params {
    let mut want = landmark_weights(plain);
    if l.plain_areas {
        want.sight_factor = l.params.sight_factor;
        want.places_vibrant = l.params.places_vibrant;
    }
    want
}

// busy_grade, like busy_factor and moderate_factor, remains in this key:
// a graded set cannot bound a cheaper, ungraded model.
fn landmark_weights(p: &Params) -> Params {
    Params {
        car_motorway_extra: 0.0,
        car_trunk_extra: 0.0,
        car_turn_extra: 0.0,
        car_turn_per_km: 0.0,
        car_turn_max: 0.0,
        car_bend_extra: 0.0,
        sides: false,
        absent_side_factor: 1.0,
        turns: false,
        right: 0.0,
        left: 0.0,
        sharp_extra: 0.0,
        u_turn: f32::INFINITY,
        left_across_busy: 0.0,
        left_across_busy_light: 0.0,
        enter_busy: 0.0,
        cross_busy: 0.0,
        cross_busy_light: 0.0,
        cross_moderate: 0.0,
        through_busy: 0.0,
        through_busy_light: 0.0,
        bike_crossings: false,
        crossing_signal_radius: 0.0,
        // Only a rider's setting uses it, and modifier_factor_max covers that.
        alley_factor: 1.0,
        // Search settings, not weights (#13).
        long_leg_m: 25_000.0,
        long_leg_weight: 1.0,
        tile_leg_weight: 1.0,
        detour_cap: 0.0,
        detour_extra_m: 0.0,
        ..p.clone()
    }
}

impl Landmarks {
    /// A lower bound on the cost from `v` to `t` by landmark `l`.
    #[inline]
    fn bound_by(&self, l: usize, v: u32, t: u32) -> f32 {
        let value = |v: u32, offset: usize| self.costs[v as usize * 2 * self.count + offset];
        let mut b = 0.0f32;
        let (ft, fv) = (value(t, l), value(v, l));
        if ft != FAR && fv != FAR {
            b = b.max((f32::from(ft) - f32::from(fv) - 1.0) * self.scale_from[l]);
        }
        let (tv, tt) = (value(v, l + self.count), value(t, l + self.count));
        if tv != FAR && tt != FAR {
            b = b.max((f32::from(tv) - f32::from(tt) - 1.0) * self.scale_to[l]);
        }
        b
    }

    /// The landmarks that bound the cost from `s` to `t` best.
    pub fn active(&self, s: u32, t: u32) -> Vec<usize> {
        self.active_count(s, t, ACTIVE)
    }

    pub fn active_count(&self, s: u32, t: u32, count: usize) -> Vec<usize> {
        let mut ls: Vec<(f32, usize)> = (0..self.count).map(|l| (self.bound_by(l, s, t), l)).collect();
        ls.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        ls.into_iter().take(count).map(|x| x.1).collect()
    }

    /// A lower bound on the cost from `v` to `t`, by the given landmarks.
    #[inline]
    pub fn bound(&self, v: u32, t: u32, active: &[usize]) -> f32 {
        active.iter().fold(0.0f32, |b, &l| b.max(self.bound_by(l, v, t)))
    }

    /// Bytes of costs held.
    pub fn bytes(&self) -> usize {
        self.costs.len() * 2
    }

    /// The mapped costs, for reading into the page cache without copying.
    pub fn mapped_sections(&self) -> [&'static [u8]; 1] {
        [bytemuck::cast_slice(self.costs)]
    }
}

// ---------------------------------------------------------------- turn-aware potentials (L03 tiles)

#[derive(Clone, Copy, PartialEq)]
struct ClipItem(f64, u32);
impl Eq for ClipItem {}
impl PartialOrd for ClipItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ClipItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.total_cmp(&self.0).then_with(|| self.1.cmp(&other.1))
    }
}

/// Reverse turn-state costs to `node`, clipped at `limit`: per junction
/// reached, the least and the most over the states arriving at it. Their
/// differences bound a route's cost including turns (historical notes).
pub(crate) fn turn_potentials<const VIA: bool>(g: &Graph, m: &Metric, node: u32, limit: f64) -> Vec<(u32, f64, f64)> {
    let mut d = vec![limit; g.n_edges() * 2 + if VIA { g.via_states.len() } else { 0 }];
    let mut touched = Vec::new();
    let mut seen = vec![false; g.n_nodes()];
    let mut heap = BinaryHeap::new();
    for &out in g.out_arcs(node) {
        for state in g.states::<VIA>(out ^ 1) {
            if m.usable(out ^ 1) {
                d[state as usize] = 0.0;
                heap.push(ClipItem(0.0, state));
            }
        }
    }
    while let Some(ClipItem(dv, state)) = heap.pop() {
        if dv > d[state as usize] {
            continue;
        }
        let physical = g.physical::<VIA>(state);
        let v = g.head(physical);
        if !seen[v as usize] {
            seen[v as usize] = true;
            touched.push(v);
        }
        let w = f64::from(m.weight(physical));
        for prev in g.predecessors::<VIA>(state) {
            let arc = g.physical::<VIA>(prev);
            if !m.usable(arc) {
                continue;
            }
            let nd = dv + w + f64::from(m.turn(arc, physical));
            if nd < d[prev as usize] {
                d[prev as usize] = nd;
                heap.push(ClipItem(nd, prev));
            }
        }
    }
    // Only visit touched junctions. A not-settled incoming state contributes
    // C to the maximum, so the envelope still includes every possible arrival.
    touched
        .into_iter()
        .map(|v| {
            let (mut low, mut high) = (limit, 0.0f64);
            for &out in g.out_arcs(v) {
                if !m.usable(out ^ 1) {
                    continue;
                }
                for state in g.states::<VIA>(out ^ 1) {
                    low = low.min(d[state as usize]);
                    high = high.max(d[state as usize]);
                }
            }
            (v, low, high)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(params: Params, plain_areas: bool) -> Arc<Landmarks> {
        Arc::new(Landmarks {
            params,
            plain_areas,
            nodes: Vec::new(),
            count: 0,
            scale_from: Vec::new(),
            scale_to: Vec::new(),
            costs: &[],
        })
    }

    /// #128: a model's new sight factor keeps the map's old sets while its
    /// areas have no sights (they bound it exactly), and only then.
    #[test]
    fn sets_on_a_map_without_sights_bound_any_sight_factor() {
        let explore = Params::builtin("explore", None).unwrap();
        assert!(explore.sight_factor > 1.0 && explore.places_vibrant);
        // A 0.35.0 set: no sight factor, the extract's vibrant blocks.
        let old = Params {
            sight_factor: 1.0,
            places_vibrant: false,
            ..explore.clone()
        };
        let (picked, divisor) = pick(&[set(old.clone(), true)], &explore).expect("the old set, on a map without sights");
        assert_eq!((picked.params.sight_factor, divisor), (1.0, 1.0));
        assert_eq!(fit(&[set(old.clone(), true)], &explore), "own");
        let (_, lambda) = crate::preferences::pick_set(&[set(old.clone(), true)], &explore).expect("exact on old areas");
        assert_eq!(lambda, 1.0);
        // On newer areas an old set would overestimate: not used as is.
        assert!(pick(&[set(old.clone(), false)], &explore).is_none());
        assert!(
            crate::preferences::pick_set(&[set(old.clone(), false)], &explore).is_none(),
            "another vibrant count"
        );
        // λ for any pair, for a custom profile (#84): another vibrant count,
        // divided by the most either count's vibrant blocks and the sights
        // lower a stretch.
        let custom = Params {
            custom: true,
            ..explore.clone()
        };
        let (_, lambda) = crate::preferences::pick_set(&[set(old, false)], &custom).expect("another vibrant count, divided");
        assert!((lambda - explore.vibrant_factor * explore.sight_factor).abs() < 1e-5, "{lambda}");
        // A set with a lower sight factor bounds a tuned request divided by the rise.
        let lower = Params {
            sight_factor: 1.0,
            ..explore.clone()
        };
        let (_, lambda) = crate::preferences::pick_set(&[set(lower, false)], &explore).expect("bounded by λ");
        assert!((lambda - explore.sight_factor).abs() < 1e-6, "{lambda}");
        // The model's own set is still found first.
        assert_eq!(pick(&[set(explore.clone(), false)], &explore).unwrap().1, 1.0);
    }

    /// #216: Chill's and Explore's sidewalk fields make some walking costs
    /// lower, so a set worked out before them (its stored model without the
    /// fields, read back at their defaults) must never be taken as theirs: it
    /// could overestimate. A custom profile may still use it, divided by the
    /// most the fields lower a stretch; other models' sets are untouched.
    #[test]
    fn sets_from_before_the_sidewalk_fields_never_bound_chill_or_explore() {
        for model in ["walk-chill", "walk-explore"] {
            let new = Params::builtin(model, None).unwrap();
            assert!(new.sidewalk_factor > 1.0 && new.quiet_unmarked_crossings);
            // As a 1.4.0 file stores it: no sidewalk fields in its JSON.
            let mut json = serde_json::to_value(&new).unwrap();
            json.as_object_mut().unwrap().remove("sidewalk_factor");
            json.as_object_mut().unwrap().remove("quiet_unmarked_crossings");
            let old: Params = serde_json::from_value(json).unwrap();
            assert_eq!((old.sidewalk_factor, old.quiet_unmarked_crossings), (1.0, false));
            for plain_areas in [false, true] {
                assert!(pick(&[set(old.clone(), plain_areas)], &new).is_none(), "{model}");
                assert_eq!(fit(&[set(old.clone(), plain_areas)], &new), "none");
            }
            let custom = Params { custom: true, ..new.clone() };
            let (_, lambda) = crate::preferences::pick_set(&[set(old.clone(), false)], &custom).expect("bounded, divided");
            assert!(lambda >= 2.5 - 1e-5, "{model}: {lambda}");
            // The old model itself still takes its own set.
            assert_eq!(pick(&[set(old.clone(), false)], &old).unwrap().1, 1.0);
        }
        let direct = Params::builtin("walk-direct", None).unwrap();
        assert_eq!(pick(&[set(direct.clone(), false)], &direct).unwrap().1, 1.0);
    }
}
