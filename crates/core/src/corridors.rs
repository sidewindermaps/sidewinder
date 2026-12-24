//! Reachable street-character corridor discovery (`POST /v1/corridors`).
//!
//! Runs a single bounded forward street tree (`Tree::forward_within`) from a
//! snapped origin, collects reached active `.char` stretches within
//! `max_duration_s`, groups contiguous same-street runs (bridging short unnamed
//! intersection edges) and unnamed waterfront promenades, chains and simplifies
//! corridor polylines, and ranks corridors by intensity, length, optional
//! time-of-day activity, and proximity.

use crate::cost::Metric;
use crate::geo::{bearing, haversine, interpolate, longitude_delta, to_deg, unwrap_longitude, wrap_longitude};
use crate::graph::{self, Graph};
use crate::search::{SearchStopped, Snap, Tree, sides};
use crate::summary::{round2, tenth};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Minimum 4-bit character nibble (`>= 4/15`) for an edge to qualify in corridor discovery.
pub const MIN_CORRIDOR_NIBBLE: u8 = 4;
/// Minimum contiguous reached length (metres) for a standard corridor.
pub const MIN_CORRIDOR_LEN_M: f64 = 120.0;
/// Minimum contiguous reached length (metres) for a high-intensity short plaza/square.
pub const MIN_PLAZA_LEN_M: f64 = 80.0;
/// Minimum intensity required for a short (`80..120 m`) plaza/square corridor.
pub const MIN_PLAZA_INTENSITY: f64 = 0.6;
/// Maximum length (metres) of an unnamed intersection edge bridged between two
/// reached stretches of the same normalized street name.
pub const BRIDGE_MAX_M: f64 = 40.0;
/// Maximum centroid separation (metres) for deduplicating overlapping fragments
/// of the same normalized street name.
pub const DEDUP_SAME_NAME_M: f64 = 150.0;
/// Maximum settled search states per forward corridor discovery tree.
pub const MAX_TREE_BUDGET: usize = 1_000_000;
/// RDP polyline simplification tolerance (metres) for emitted corridor geometry.
const SIMPLIFY_M: f64 = 3.0;
/// Maximum number of polylines emitted per corridor (longest first).
pub const MAX_CORRIDOR_POLYLINES: usize = 12;
/// Maximum total vertices emitted across all polylines of a single corridor.
pub const MAX_CORRIDOR_VERTICES: usize = 400;

/// Query specification for reachable corridor discovery.
#[derive(Clone, Debug)]
pub struct CorridorsQuery {
    /// Maximum physical travel duration from `src`, seconds.
    pub max_duration_s: f64,
    /// `(slot_index, channel_name)` pairs to evaluate in the loaded `.char` sidecar.
    pub theme_slots: Vec<(usize, String)>,
    /// Optional local time-of-day weights `[morning, day, evening, late]`.
    pub tod_weights: Option<[f32; 4]>,
    /// Maximum number of corridors returned (`1..=20`).
    pub limit: usize,
}

/// One discovered reachable street-character corridor.
///
/// Field ordering follows ASCII camelCase order so serialized JSON matches
/// `serde_json::Value` deterministic key order byte-for-byte.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredCorridor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<f64>,
    pub center: [f64; 2],
    pub entry: [f64; 2],
    pub geometry: Vec<Vec<[f64; 2]>>,
    pub intensity: f64,
    pub length: f64,
    pub min_distance: f64,
    pub min_duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub places: Option<Vec<serde_json::Value>>,
    pub scores: BTreeMap<String, f64>,
    pub street: String,
    pub themes: Vec<String>,
}

/// Result of [`discover`].
#[derive(Clone, Debug)]
pub struct CorridorsResult {
    pub corridors: Vec<DiscoveredCorridor>,
    pub settled: usize,
    /// True when the forward tree hit `MAX_TREE_BUDGET` before exhausting all
    /// streets within `max_duration_s`.
    pub truncated: bool,
}

#[inline]
fn round5(x: f64) -> f64 {
    (x * 1e5).round() / 1e5 + 0.0
}

/// Street name string id for stretch `e`, falling back to `PathName::beside`
/// for mapped sidewalks and sidepaths.
#[inline]
pub(crate) fn edge_street_name_id(g: &Graph, e: u32) -> u32 {
    let w = g.way_of(e * 2);
    if w.name != 0 { w.name } else { g.path_name(e).map_or(0, |pn| pn.beside) }
}

/// Lightweight case- and punctuation-insensitive street name key for corridor grouping.
pub(crate) fn normalize_street_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Representative midpoint of stretch `e` in `[lng, lat]` degrees (antimeridian-safe).
pub(crate) fn edge_midpoint(g: &Graph, e: u32) -> [f64; 2] {
    let pts = g.edge_points(e as usize);
    if pts.is_empty() {
        return [0.0, 0.0];
    }
    if pts.len() == 1 {
        return [to_deg(pts[0][0]), to_deg(pts[0][1])];
    }
    let mut total = 0.0;
    for w in pts.windows(2) {
        total += haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    }
    let half = total * 0.5;
    let mut acc = 0.0;
    for (idx, w) in pts.windows(2).enumerate() {
        let a = [to_deg(w[0][0]), to_deg(w[0][1])];
        let b = [to_deg(w[1][0]), to_deg(w[1][1])];
        let d = haversine(a, b);
        if acc + d >= half || idx + 2 == pts.len() {
            let f = if d > 0.0 { ((half - acc) / d).clamp(0.0, 1.0) } else { 0.5 };
            return interpolate(a, b, f);
        }
        acc += d;
    }
    [to_deg(pts[0][0]), to_deg(pts[0][1])]
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self { parent: (0..n).collect() }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

/// Simplifies a `[lng, lat]` polyline with Ramer-Douglas-Peucker at `tol_m` metres
/// and rounds retained vertices to 5 decimal places.
fn simplify_polyline(pts: &[[f64; 2]], tol_m: f64) -> Vec<[f64; 2]> {
    if pts.len() <= 2 {
        return pts.iter().map(|p| [round5(p[0]), round5(p[1])]).collect();
    }
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];
    let tol2 = tol_m * tol_m;
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let kx = pts[a][1].to_radians().cos().abs().max(1e-6) * 111_320.0;
        let ky = 110_540.0;
        let bx = longitude_delta(pts[a][0], pts[b][0]) * kx;
        let by = (pts[b][1] - pts[a][1]) * ky;
        let l2 = bx * bx + by * by;
        let (mut far, mut far_d2) = (a, 0.0);
        for (i, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let px = longitude_delta(pts[a][0], p[0]) * kx;
            let py = (p[1] - pts[a][1]) * ky;
            let t = if l2 > 0.0 { ((px * bx + py * by) / l2).clamp(0.0, 1.0) } else { 0.0 };
            let dx = px - t * bx;
            let dy = py - t * by;
            let d2 = dx * dx + dy * dy;
            if d2 > far_d2 {
                far = i;
                far_d2 = d2;
            }
        }
        if far_d2 > tol2 {
            keep[far] = true;
            stack.push((a, far));
            stack.push((far, b));
        }
    }
    let mut out = Vec::new();
    for (i, &k) in keep.iter().enumerate() {
        if k {
            let p = [round5(pts[i][0]), round5(pts[i][1])];
            if out.last() != Some(&p) {
                out.push(p);
            }
        }
    }
    if out.len() == 1 && pts.len() >= 2 {
        out.push([round5(pts[pts.len() - 1][0]), round5(pts[pts.len() - 1][1])]);
    }
    out
}

/// Undirected edge chaining: turns a set of corridor stretches into smooth,
/// connected polylines ordered deterministically.
fn chain_edges_to_polylines(g: &Graph, edges: &[u32]) -> Vec<Vec<[f64; 2]>> {
    if edges.is_empty() {
        return Vec::new();
    }
    let mut sorted_edges = edges.to_vec();
    sorted_edges.sort_unstable();
    sorted_edges.dedup();

    let mut adj: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, &e) in sorted_edges.iter().enumerate() {
        let u = g.edge_from(e as usize);
        let v = g.edge_to(e as usize);
        adj.entry(u).or_default().push(idx);
        if v != u {
            adj.entry(v).or_default().push(idx);
        }
    }

    let mut used = vec![false; sorted_edges.len()];
    let mut polylines: Vec<Vec<[f64; 2]>> = Vec::new();

    let append_edge = |line: &mut Vec<[f64; 2]>, e: u32, forward: bool| {
        let raw = g.edge_points(e as usize);
        if raw.is_empty() {
            return;
        }
        let skip = usize::from(!line.is_empty());
        if forward {
            for p in raw.iter().skip(skip) {
                line.push([to_deg(p[0]), to_deg(p[1])]);
            }
        } else {
            for p in raw.iter().rev().skip(skip) {
                line.push([to_deg(p[0]), to_deg(p[1])]);
            }
        }
    };

    let trace = |start_v: u32, first_idx: usize, used: &mut [bool]| -> Vec<[f64; 2]> {
        let mut line = Vec::new();
        let mut cur_v = start_v;
        let mut next_idx = Some(first_idx);

        while let Some(idx) = next_idx {
            used[idx] = true;
            let e = sorted_edges[idx];
            let u = g.edge_from(e as usize);
            let v = g.edge_to(e as usize);
            let forward = cur_v == u;
            let other = if forward { v } else { u };
            let de = e * 2 + u32::from(!forward);
            append_edge(&mut line, e, forward);
            let pb = g.bearing_in(de);
            cur_v = other;

            next_idx = adj.get(&cur_v).and_then(|inc| {
                let mut best: Option<(f64, usize)> = None;
                for &cand in inc {
                    if used[cand] {
                        continue;
                    }
                    let ce = sorted_edges[cand];
                    let c_fwd = cur_v == g.edge_from(ce as usize);
                    let c_de = ce * 2 + u32::from(!c_fwd);
                    let d = (g.bearing_out(c_de) - pb).rem_euclid(360.0);
                    let turn_err = d.min(360.0 - d);
                    if best.is_none_or(|(err, _)| turn_err < err - 1e-6) {
                        best = Some((turn_err, cand));
                    }
                }
                best.map(|(_, cand)| cand)
            });
        }
        line
    };

    // Start from endpoints (degree == 1), then odd-degree junctions, then remaining cycles.
    let mut raw_polylines: Vec<Vec<[f64; 2]>> = Vec::new();
    for pass in 0..3 {
        let starts: Vec<(u32, usize)> = adj
            .iter()
            .filter_map(|(&v, inc)| {
                let deg = inc.iter().filter(|&&i| !used[i]).count();
                let take = match pass {
                    0 => deg == 1,
                    1 => deg % 2 == 1,
                    _ => deg > 0,
                };
                take.then(|| inc.iter().copied().find(|&i| !used[i]).map(|i| (v, i))).flatten()
            })
            .collect();
        for (v, first_idx) in starts {
            if used[first_idx] {
                continue;
            }
            let poly = trace(v, first_idx, &mut used);
            if poly.len() >= 2 {
                raw_polylines.push(poly);
            }
        }
    }

    // Sort longest polyline first and cap polyline count for bounded GeoJSON payloads.
    let poly_len = |pts: &[[f64; 2]]| -> f64 { pts.windows(2).map(|w| haversine(w[0], w[1])).sum() };
    raw_polylines.sort_by(|a, b| poly_len(b).total_cmp(&poly_len(a)));
    raw_polylines.truncate(MAX_CORRIDOR_POLYLINES);

    // Simplify and enforce per-corridor vertex budget by widening RDP tolerance smoothly.
    let mut tol = SIMPLIFY_M;
    for step in 0..7 {
        polylines.clear();
        let mut total_verts = 0usize;
        for raw in &raw_polylines {
            let simp = simplify_polyline(raw, tol);
            if simp.len() >= 2 {
                total_verts += simp.len();
                polylines.push(simp);
            }
        }
        if total_verts <= MAX_CORRIDOR_VERTICES || step == 6 {
            break;
        }
        tol *= 1.8;
    }

    // Hard safety cap if widening tolerance still exceeded `MAX_CORRIDOR_VERTICES`.
    let total_verts: usize = polylines.iter().map(Vec::len).sum();
    if total_verts > MAX_CORRIDOR_VERTICES && !polylines.is_empty() {
        let n = polylines.len();
        let mut remaining = MAX_CORRIDOR_VERTICES;
        for (i, poly) in polylines.iter_mut().enumerate() {
            let min_later = (n - 1 - i) * 2;
            let share = ((poly.len() * MAX_CORRIDOR_VERTICES) / total_verts)
                .max(2)
                .min(remaining.saturating_sub(min_later).max(2));
            if poly.len() > share {
                let last_idx = poly.len() - 1;
                let mut sub = Vec::with_capacity(share);
                for k in 0..share {
                    let pos = if k + 1 == share { last_idx } else { (k * last_idx) / (share - 1).max(1) };
                    sub.push(poly[pos]);
                }
                *poly = sub;
            }
            remaining = remaining.saturating_sub(poly.len());
        }
    }
    polylines
}

#[derive(Clone, Copy)]
struct ReachedActive {
    edge: u32,
    min_duration: f64,
    min_distance: f64,
    entry_pt: [f64; 2],
}

/// Discovers and ranks reachable street-character corridors from `src` within
/// `query.max_duration_s` physical travel time.
pub fn discover(g: &Graph, m: &Metric, src: &Snap, tree: &mut Tree, query: &CorridorsQuery) -> Result<CorridorsResult, SearchStopped> {
    tree.control.request_result()?;
    if tree.control.max_settled == 0 {
        return Err(SearchStopped::Exhausted);
    }
    if !g.has_character() || query.theme_slots.is_empty() || query.limit == 0 || !query.max_duration_s.is_finite() || query.max_duration_s <= 0.0 {
        return Ok(CorridorsResult {
            corridors: Vec::new(),
            settled: 0,
            truncated: false,
        });
    }

    // Pass `MAX_TREE_BUDGET` directly as `cap.budget` so `tree.control.max_settled`
    // and `tree.control.work` remain enforced by `WorkBatch` and surface
    // `SearchStopped::Exhausted` rather than pausing silently.
    tree.forward_within(g, m, src, query.max_duration_s as f32, MAX_TREE_BUDGET);
    tree.result()?;
    let settled = tree.settled;
    let finished = tree.finished();
    let truncated = !finished;
    let frontier = tree.frontier();

    let sided = m.sided();
    let via = (!sided && m.has_via_bans()).then(|| g.via_tables(m.is_car()));
    let mut reader = m.fast_reader();

    let wf_slot = g.char_builtin_slot(graph::CH_WATERFRONT);
    let wf_in_query = wf_slot.is_some_and(|ws| query.theme_slots.iter().any(|&(s, _)| s == ws));

    let edge_matches_query = |e: u32| -> bool {
        let Some(packed) = g.char_scores_packed(e as usize) else {
            return false;
        };
        for &(slot, _) in &query.theme_slots {
            let byte = packed[slot >> 1];
            let nib = if slot & 1 == 0 { byte & 0x0f } else { byte >> 4 };
            if nib >= MIN_CORRIDOR_NIBBLE {
                return true;
            }
        }
        false
    };

    let mut reached_map: HashMap<u32, ReachedActive> = HashMap::new();
    let mut record = |e: u32, dur: f64, dist: f64, entry_pt: [f64; 2]| {
        reached_map
            .entry(e)
            .and_modify(|cur| {
                if dur < cur.min_duration - 1e-6 || ((dur - cur.min_duration).abs() <= 1e-6 && dist < cur.min_distance) {
                    cur.min_duration = dur;
                    cur.min_distance = dist;
                    cur.entry_pt = entry_pt;
                }
            })
            .or_insert(ReachedActive {
                edge: e,
                min_duration: dur,
                min_distance: dist,
                entry_pt,
            });
    };

    // Always consider `src.edge` itself at (0 s, 0 m) when usable and active.
    if (m.usable(src.edge * 2) || m.usable(src.edge * 2 + 1)) && edge_matches_query(src.edge) {
        record(src.edge, 0.0, 0.0, src.point);
    }

    for (i, (id, (cost, len_m, t))) in tree.reached().enumerate() {
        if i % 4096 == 0 {
            tree.control.request_result()?;
        }
        let de = if sided {
            sides::decode(g, id).0
        } else if let Some(via) = via {
            via.physical::<true>(id)
        } else {
            id
        };
        let e = de >> 1;
        if e == src.edge {
            continue;
        }
        if !finished && cost >= frontier {
            continue;
        }
        if !t.is_finite() {
            continue;
        }
        let edge_s = reader.seconds(de);
        let entry_t = f64::from((t - edge_s).max(0.0));
        if entry_t > query.max_duration_s {
            continue;
        }
        if !edge_matches_query(e) {
            continue;
        }
        let edge_l = g.edge_len(e as usize);
        let entry_d = f64::from((len_m - edge_l).max(0.0));
        let entry_pt = g.coord(g.tail(de));
        record(e, entry_t, entry_d, entry_pt);
    }

    if reached_map.is_empty() {
        return Ok(CorridorsResult {
            corridors: Vec::new(),
            settled,
            truncated,
        });
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum GroupKey {
        Named(u32),
        UnnamedWaterfront,
    }

    // Intern normalized street names by `name_id` so the bridging loop never
    // allocates per outgoing arc (`0` = unnamed / empty after normalization).
    let mut name_id_to_key: HashMap<u32, u32> = HashMap::new();
    let mut norm_to_key: HashMap<String, u32> = HashMap::new();
    let mut next_name_key = 1u32;
    let mut intern_name_id = |name_id: u32| -> Option<u32> {
        if name_id == 0 {
            return None;
        }
        if let Some(&k) = name_id_to_key.get(&name_id) {
            return (k != 0).then_some(k);
        }
        let norm = normalize_street_key(g.name(name_id));
        let k = if norm.is_empty() {
            0
        } else if let Some(&existing) = norm_to_key.get(&norm) {
            existing
        } else {
            let assigned = next_name_key;
            next_name_key += 1;
            norm_to_key.insert(norm, assigned);
            assigned
        };
        name_id_to_key.insert(name_id, k);
        (k != 0).then_some(k)
    };

    struct ActiveItem {
        reached: ReachedActive,
        key: GroupKey,
        name_id: u32,
        is_beside_sidewalk: bool,
    }

    let mut items: Vec<ActiveItem> = Vec::with_capacity(reached_map.len());
    let mut keys_order: Vec<u32> = reached_map.keys().copied().collect();
    keys_order.sort_unstable();

    for (idx, e) in keys_order.into_iter().enumerate() {
        if idx & 1023 == 0 && tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        let reached = reached_map[&e];
        let w = g.way_of(e * 2);
        let name_id = edge_street_name_id(g, e);
        let is_beside_sidewalk = w.has2(graph::W2_SIDEWALK) && w.name == 0;
        let key = if let Some(k) = intern_name_id(name_id) {
            GroupKey::Named(k)
        } else if wf_in_query && wf_slot.is_some_and(|ws| g.char_raw_nibble(e as usize, ws) >= MIN_CORRIDOR_NIBBLE) {
            GroupKey::UnnamedWaterfront
        } else {
            continue;
        };
        items.push(ActiveItem {
            reached,
            key,
            name_id,
            is_beside_sidewalk,
        });
    }

    if items.is_empty() {
        return Ok(CorridorsResult {
            corridors: Vec::new(),
            settled,
            truncated,
        });
    }

    // Index items by endpoint vertex for direct and <= 40 m unnamed-bridge connectivity.
    let mut by_vertex: HashMap<u32, Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        if idx & 1023 == 0 && tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        let e = item.reached.edge as usize;
        let u = g.edge_from(e);
        let v = g.edge_to(e);
        by_vertex.entry(u).or_default().push(idx);
        if v != u {
            by_vertex.entry(v).or_default().push(idx);
        }
    }

    let mut uf = UnionFind::new(items.len());
    // 1. Direct shared vertex connectivity.
    for (vi, inc) in by_vertex.values().enumerate() {
        if vi & 1023 == 0 && tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        for a in 0..inc.len() {
            for b in (a + 1)..inc.len() {
                let (ia, ib) = (inc[a], inc[b]);
                if items[ia].key == items[ib].key {
                    uf.union(ia, ib);
                }
            }
        }
    }
    // 2. Bridge unnamed intersection edges <= BRIDGE_MAX_M between two edges of the same street name
    //    (and short unnamed links between unnamed waterfront runs).
    for (ia, item) in items.iter().enumerate() {
        if ia & 1023 == 0 && tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        let e = item.reached.edge as usize;
        for u in [g.edge_from(e), g.edge_to(e)] {
            for &arc in g.out_arcs(u) {
                let bridge = arc >> 1;
                if bridge == item.reached.edge || f64::from(g.edge_len(bridge as usize)) > BRIDGE_MAX_M {
                    continue;
                }
                let bridge_key = intern_name_id(edge_street_name_id(g, bridge));
                let bridge_ok = match item.key {
                    GroupKey::Named(k) => bridge_key.is_none() || bridge_key == Some(k),
                    GroupKey::UnnamedWaterfront => bridge_key.is_none(),
                };
                if !bridge_ok {
                    continue;
                }
                let far = g.head(arc);
                if let Some(far_inc) = by_vertex.get(&far) {
                    for &ib in far_inc {
                        if items[ib].key == item.key {
                            uf.union(ia, ib);
                        }
                    }
                }
            }
        }
    }

    let mut clusters: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..items.len() {
        clusters.entry(uf.find(idx)).or_default().push(idx);
    }

    struct Ranked {
        rank_score: f64,
        norm_key: String,
        edges: Vec<u32>,
        corridor: DiscoveredCorridor,
    }

    let has_tod = query.tod_weights.is_some() && g.has_tod();
    let mut candidates: Vec<Ranked> = Vec::new();

    for (ci, member_indices) in clusters.into_values().enumerate() {
        if ci & 255 == 0 && tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        // Earliest entry across ALL members (including parallel sidewalks a walker enters first).
        let earliest = member_indices
            .iter()
            .map(|&idx| items[idx].reached)
            .min_by(|a, b| {
                a.min_duration
                    .total_cmp(&b.min_duration)
                    .then_with(|| a.min_distance.total_cmp(&b.min_distance))
                    .then_with(|| a.edge.cmp(&b.edge))
            })
            .unwrap();

        // Avoid double-counting parallel `PathName::beside` sidewalks when substantial
        // roadway edges are present, without letting a short roadway stub erase a
        // `sidewalk=separate` corridor.
        let mut roadway_len = 0.0f64;
        let mut sidewalk_len = 0.0f64;
        for &idx in &member_indices {
            let l = f64::from(g.edge_len(items[idx].reached.edge as usize)).max(0.0);
            if items[idx].is_beside_sidewalk {
                sidewalk_len += l;
            } else {
                roadway_len += l;
            }
        }
        let geom_members: Vec<usize> = if roadway_len >= 0.5 * sidewalk_len && roadway_len >= MIN_CORRIDOR_LEN_M {
            member_indices.iter().copied().filter(|&idx| !items[idx].is_beside_sidewalk).collect()
        } else if sidewalk_len > roadway_len {
            member_indices.iter().copied().filter(|&idx| items[idx].is_beside_sidewalk).collect()
        } else {
            member_indices
        };

        let mut total_len = 0.0f64;
        let mut theme_weighted = vec![0.0f64; query.theme_slots.len()];
        let mut theme_has_active = vec![false; query.theme_slots.len()];
        let mut intensity_weighted = 0.0f64;
        let mut tod_weighted = 0.0f64;
        let mut name_lengths: HashMap<&str, f64> = HashMap::new();
        let mut edges_vec: Vec<u32> = Vec::with_capacity(geom_members.len());
        let mut first_lon: Option<f64> = None;
        let mut sum_lon = 0.0f64;
        let mut sum_lat = 0.0f64;

        for &idx in &geom_members {
            let item = &items[idx];
            let e = item.reached.edge;
            let len = f64::from(g.edge_len(e as usize)).max(0.0);
            if len <= 0.0 {
                continue;
            }
            edges_vec.push(e);
            total_len += len;
            let display_name = g.name(item.name_id).trim();
            if !display_name.is_empty() {
                *name_lengths.entry(display_name).or_insert(0.0) += len;
            }

            let mid = edge_midpoint(g, e);
            let base_lon = *first_lon.get_or_insert(mid[0]);
            sum_lon += unwrap_longitude(base_lon, mid[0]) * len;
            sum_lat += mid[1] * len;

            let mut edge_max = 0.0f64;
            let mut has_urban_theme = false;
            if let Some(packed) = g.char_scores_packed(e as usize) {
                for (ti, &(slot, _)) in query.theme_slots.iter().enumerate() {
                    let byte = packed[slot >> 1];
                    let nib = if slot & 1 == 0 { byte & 0x0f } else { byte >> 4 };
                    if nib > 0 {
                        let s = f64::from(nib) / 15.0;
                        theme_weighted[ti] += len * s;
                        if nib >= MIN_CORRIDOR_NIBBLE {
                            theme_has_active[ti] = true;
                            if Some(slot) != wf_slot {
                                has_urban_theme = true;
                            }
                        }
                        if s > edge_max {
                            edge_max = s;
                        }
                    }
                }
            }
            intensity_weighted += len * edge_max;

            if let Some(tw) = query.tod_weights
                && has_tod
            {
                let edge_act = if !has_urban_theme && wf_slot.is_some_and(|ws| g.char_raw_nibble(e as usize, ws) >= MIN_CORRIDOR_NIBBLE) {
                    1.0
                } else {
                    f64::from(g.char_tod_activity(e as usize, tw))
                };
                tod_weighted += len * edge_act;
            }
        }

        if total_len <= 0.0 {
            continue;
        }
        let intensity = round2((intensity_weighted / total_len).clamp(0.0, 1.0));
        let qualifies = total_len >= MIN_CORRIDOR_LEN_M || (total_len >= MIN_PLAZA_LEN_M && intensity >= MIN_PLAZA_INTENSITY);
        if !qualifies {
            continue;
        }

        let mut scores = BTreeMap::new();
        let mut theme_pairs: Vec<(String, f64)> = Vec::new();
        for (ti, (_, name)) in query.theme_slots.iter().enumerate() {
            if theme_has_active[ti] {
                let s = round2((theme_weighted[ti] / total_len).clamp(0.0, 1.0));
                if s > 0.0 {
                    scores.insert(name.clone(), s);
                    theme_pairs.push((name.clone(), s));
                }
            }
        }
        if scores.is_empty() {
            continue;
        }
        theme_pairs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let themes: Vec<String> = theme_pairs.into_iter().map(|(n, _)| n).collect();

        let street = match items[geom_members[0]].key {
            GroupKey::Named(_) => name_lengths
                .into_iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(a.0)))
                .map_or_else(String::new, |(s, _)| s.to_string()),
            GroupKey::UnnamedWaterfront => "Waterfront".to_string(),
        };
        let norm_key = normalize_street_key(&street);

        let center = [round5(wrap_longitude(sum_lon / total_len)), round5(sum_lat / total_len)];
        let entry = [round5(earliest.entry_pt[0]), round5(earliest.entry_pt[1])];
        let min_duration = tenth(earliest.min_duration).min(query.max_duration_s);
        let min_distance = tenth(earliest.min_distance);
        let activity = has_tod.then(|| round2((tod_weighted / total_len).clamp(0.0, 1.0)));
        let activity_factor = activity.map_or(1.0, |a| 0.35 + 0.65 * a);
        let length = tenth(total_len);

        let rank_score =
            intensity * (total_len / 200.0).sqrt().clamp(0.6, 2.5) * activity_factor * (1.0 / (1.0 + 0.15 * min_duration / query.max_duration_s.max(1.0)));

        candidates.push(Ranked {
            rank_score,
            norm_key,
            edges: edges_vec,
            corridor: DiscoveredCorridor {
                activity,
                center,
                entry,
                geometry: Vec::new(),
                intensity,
                length,
                min_distance,
                min_duration,
                places: None,
                scores,
                street,
                themes,
            },
        });
    }

    if tree.control.is_cancelled() {
        return Err(SearchStopped::Cancelled);
    }

    candidates.sort_by(|a, b| {
        b.rank_score
            .total_cmp(&a.rank_score)
            .then_with(|| a.corridor.min_duration.total_cmp(&b.corridor.min_duration))
            .then_with(|| a.corridor.street.cmp(&b.corridor.street))
            .then_with(|| a.corridor.center[0].total_cmp(&b.corridor.center[0]))
            .then_with(|| a.corridor.center[1].total_cmp(&b.corridor.center[1]))
    });

    // Deduplicate overlapping same-name fragments within 150 m and chain/simplify
    // geometry ONLY for the `<= query.limit` winning corridors.
    let mut kept: Vec<(String, [f64; 2])> = Vec::with_capacity(query.limit);
    let mut corridors = Vec::with_capacity(query.limit);
    for mut cand in candidates {
        if corridors.len() >= query.limit {
            break;
        }
        let dup = kept
            .iter()
            .any(|(name, center)| *name == cand.norm_key && haversine(*center, cand.corridor.center) <= DEDUP_SAME_NAME_M);
        if dup {
            continue;
        }
        if tree.control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        cand.corridor.geometry = chain_edges_to_polylines(g, &cand.edges);
        kept.push((cand.norm_key, cand.corridor.center));
        corridors.push(cand.corridor);
    }

    Ok(CorridorsResult { corridors, settled, truncated })
}

/// Shortest angular difference in radians `[0, PI]` between two bearings in radians.
#[inline]
pub(crate) fn bearing_diff_rad(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(std::f64::consts::TAU);
    d.min(std::f64::consts::TAU - d)
}

/// Clockwise bearing from `a` to `b` in radians.
#[inline]
pub(crate) fn bearing_rad(a: [f64; 2], b: [f64; 2]) -> f64 {
    bearing(a, b).to_radians()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{Params, tod_weights_for_local_time_quantized};
    use crate::kinds::{self, RoadClass};
    use crate::test_support::{Network, at, attach_character_with_tod};

    fn attach_strings(g: &mut Graph, strings: &[&str]) {
        let mut offsets = Vec::with_capacity(strings.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in strings {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
    }

    fn pt(x_m: f64, y_m: f64) -> [i32; 2] {
        [(x_m / 111_320.0 * 1e7).round() as i32, (y_m / 110_540.0 * 1e7).round() as i32]
    }

    #[test]
    fn discovers_bridges_ranks_filters_and_reflects_tod_activity() {
        // Origin at (0, 0).
        // East branch: "Cafe Row" split by a 25 m unnamed intersection edge -> bridges into one 240 m corridor!
        //   0=(0,0) -> 1=(100,0) approach
        //   1=(100,0) -> 2=(220,0) Cafe Row piece 1 (120 m)
        //   2=(220,0) -> 3=(245,0) unnamed intersection bridge (25 m)
        //   3=(245,0) -> 4=(365,0) Cafe Row piece 2 (120 m)
        // North branch: "Bar Row" (240 m) reachable in ~20 s
        //   0=(0,0) -> 5=(0,100) approach
        //   5=(0,100) -> 6=(0,340) Bar Row (240 m)
        // Far West branch: "Far Row" at 2500 m (> 120 s bike ride at 5 m/s) -> must be excluded at maxDuration=120!
        //   0=(0,0) -> 7=(-2500,0) -> 8=(-2800,0)
        // South branch: unnamed waterfront promenade (200 m)
        //   0=(0,0) -> 9=(0,-100) -> 10=(0,-300)
        let mut net = Network::new(&[
            pt(0.0, 0.0),
            pt(100.0, 0.0),
            pt(220.0, 0.0),
            pt(245.0, 0.0),
            pt(365.0, 0.0),
            pt(0.0, 100.0),
            pt(0.0, 340.0),
            pt(-2500.0, 0.0),
            pt(-2800.0, 0.0),
            pt(0.0, -100.0),
            pt(0.0, -300.0),
        ]);
        net.edge(0, 1).way.name = 1; // 0: approach
        net.edge(1, 2).way.name = 2; // 1: Cafe Row part 1
        net.edge(2, 3).way.name = 0; // 2: 25 m unnamed bridge
        net.edge(3, 4).way.name = 2; // 3: Cafe Row part 2
        net.edge(0, 5).way.name = 1; // 4: north approach
        net.edge(5, 6).way.name = 3; // 5: Bar Row
        net.edge(0, 7).way.name = 1; // 6: far west approach (2500 m)
        net.edge(7, 8).way.name = 4; // 7: Far Row (300 m)
        net.edge(0, 9).way.name = 1; // 8: south approach
        {
            let e = net.edge(9, 10); // 9: unnamed waterfront promenade
            e.way.name = 0;
            e.way.road_class = RoadClass::Path as u8;
            e.way.level = kinds::QUIET;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Approach Rd", "Cafe Row", "Bar Row", "Far Row"]);
        attach_character_with_tod(
            &mut g,
            &["vibrant", "nightlife", "food", "waterfront"],
            &[
                (1, &[14, 0, 14, 0]),
                (3, &[14, 0, 14, 0]),
                (5, &[14, 15, 0, 0]),
                (7, &[15, 15, 15, 0]),
                (9, &[0, 0, 0, 15]),
            ],
            &[
                (1, [15, 13, 2, 0]),
                (3, [15, 13, 2, 0]),
                (5, [0, 2, 13, 15]),
                (7, [15, 15, 15, 15]),
                (9, [0, 0, 0, 0]),
            ],
        );

        let m = Metric::new(&g, Params::builtin("safer", None).unwrap());
        let src = at(&g, 0, 0.0);
        let mut tree = Tree::new(&g);

        let all_slots = vec![(0, "vibrant".into()), (1, "nightlife".into()), (2, "food".into()), (3, "waterfront".into())];

        // 1. Morning 09:00 within 120 s: Cafe Row bridged (240 m) ranks above Bar Row; Far Row excluded; Waterfront included with activity=1.0!
        let morning = discover(
            &g,
            &m,
            &src,
            &mut tree,
            &CorridorsQuery {
                max_duration_s: 120.0,
                theme_slots: all_slots.clone(),
                tod_weights: Some(tod_weights_for_local_time_quantized(9, 0)),
                limit: 8,
            },
        )
        .unwrap();
        let names: Vec<&str> = morning.corridors.iter().map(|c| c.street.as_str()).collect();
        assert!(!names.contains(&"Far Row"), "Far Row beyond 120s must be excluded: {names:?}");
        assert!(names.contains(&"Cafe Row"), "{names:?}");
        assert!(names.contains(&"Bar Row"), "{names:?}");
        assert!(names.contains(&"Waterfront"), "{names:?}");

        let cafe_m = morning.corridors.iter().find(|c| c.street == "Cafe Row").unwrap();
        let bar_m = morning.corridors.iter().find(|c| c.street == "Bar Row").unwrap();
        let wf_m = morning.corridors.iter().find(|c| c.street == "Waterfront").unwrap();
        assert!(cafe_m.length >= 230.0, "Cafe Row must bridge 25 m unnamed gap: {}", cafe_m.length);
        assert!(cafe_m.activity.unwrap() > 0.9, "Cafe Row morning activity: {:?}", cafe_m.activity);
        assert!(bar_m.activity.unwrap() < 0.15, "Bar Row morning activity: {:?}", bar_m.activity);
        assert_eq!(wf_m.activity, Some(1.0), "Waterfront unaffected by time of day");

        let cafe_pos_m = morning.corridors.iter().position(|c| c.street == "Cafe Row").unwrap();
        let bar_pos_m = morning.corridors.iter().position(|c| c.street == "Bar Row").unwrap();
        assert!(cafe_pos_m < bar_pos_m, "Cafe Row should outrank Bar Row at 09:00");

        // 2. Late night 23:30: Bar Row outranks Cafe Row!
        let late = discover(
            &g,
            &m,
            &src,
            &mut tree,
            &CorridorsQuery {
                max_duration_s: 120.0,
                theme_slots: all_slots,
                tod_weights: Some(tod_weights_for_local_time_quantized(23, 30)),
                limit: 8,
            },
        )
        .unwrap();
        let cafe_pos_l = late.corridors.iter().position(|c| c.street == "Cafe Row").unwrap();
        let bar_pos_l = late.corridors.iter().position(|c| c.street == "Bar Row").unwrap();
        assert!(bar_pos_l < cafe_pos_l, "Bar Row should outrank Cafe Row at 23:30");

        // 3. Theme filter `nightlife` returns ONLY Bar Row.
        let night_only = discover(
            &g,
            &m,
            &src,
            &mut tree,
            &CorridorsQuery {
                max_duration_s: 120.0,
                theme_slots: vec![(1, "nightlife".into())],
                tod_weights: None,
                limit: 8,
            },
        )
        .unwrap();
        assert_eq!(night_only.corridors.len(), 1);
        assert_eq!(night_only.corridors[0].street, "Bar Row");
        assert_eq!(night_only.corridors[0].activity, None);
        assert!(!night_only.truncated);

        // 4. CRITICAL-2: `max_settled == 0` and tight `max_settled` return `SearchStopped::Exhausted`, never `Ok`.
        let q_exhaust = CorridorsQuery {
            max_duration_s: 120.0,
            theme_slots: vec![(0, "vibrant".into())],
            tod_weights: None,
            limit: 8,
        };
        tree.control = crate::search::SearchControl {
            max_settled: 0,
            ..Default::default()
        };
        assert_eq!(discover(&g, &m, &src, &mut tree, &q_exhaust).unwrap_err(), SearchStopped::Exhausted);
        tree.control = crate::search::SearchControl {
            max_settled: 2,
            ..Default::default()
        };
        assert_eq!(discover(&g, &m, &src, &mut tree, &q_exhaust).unwrap_err(), SearchStopped::Exhausted);

        // 5. LOW-1: Fractional `max_duration_s` never emits `min_duration > max_duration_s`.
        tree.control = Default::default();
        let exact_entry = bar_m.min_duration;
        let q_frac = CorridorsQuery {
            max_duration_s: exact_entry + 0.04,
            theme_slots: vec![(1, "nightlife".into())],
            tod_weights: None,
            limit: 8,
        };
        let frac_res = discover(&g, &m, &src, &mut tree, &q_frac).unwrap();
        for c in &frac_res.corridors {
            assert!(
                c.min_duration <= q_frac.max_duration_s,
                "min_duration {} exceeded max_duration_s {}",
                c.min_duration,
                q_frac.max_duration_s
            );
        }
    }

    #[test]
    fn sidewalk_separate_corridor_not_erased_by_short_roadway_stub_and_geometry_is_capped() {
        // HIGH-4: A 300 m `sidewalk=separate` corridor (`W2_SIDEWALK`, `w.name == 0`,
        // `PathName::beside = "Grand Ave"`) joined at one junction to a 15 m named
        // roadway stub (`"Grand Ave"`). The 15 m stub must NOT erase the 300 m sidewalk!
        let mut net = Network::new(&[pt(0.0, 0.0), pt(100.0, 0.0), pt(200.0, 0.0), pt(300.0, 0.0), pt(315.0, 0.0)]);
        for k in 0..3u32 {
            let sw = net.edge(k, k + 1);
            sw.way.road_class = RoadClass::Footway as u8;
            sw.way.flags2 |= graph::W2_SIDEWALK;
            sw.way.name = 0;
        }
        {
            let stub = net.edge(3, 4);
            stub.way.road_class = RoadClass::Residential as u8;
            stub.way.name = 1; // "Grand Ave" (15 m stub)
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Grand Ave"]);
        let pn = vec![
            graph::PathName {
                edge: 0,
                beside: 1,
                beside_dm: 50,
                crosses: 0,
            },
            graph::PathName {
                edge: 1,
                beside: 1,
                beside_dm: 50,
                crosses: 0,
            },
            graph::PathName {
                edge: 2,
                beside: 1,
                beside_dm: 50,
                crosses: 0,
            },
        ];
        g.path_names = Box::leak(pn.into_boxed_slice());
        crate::test_support::attach_character(&mut g, &["vibrant"], &[(0, &[14]), (1, &[14]), (2, &[14]), (3, &[14])]);

        let m = Metric::new(&g, Params::builtin("walk-direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let mut tree = Tree::new(&g);
        let res = discover(
            &g,
            &m,
            &src,
            &mut tree,
            &CorridorsQuery {
                max_duration_s: 600.0,
                theme_slots: vec![(0, "vibrant".into())],
                tod_weights: None,
                limit: 8,
            },
        )
        .unwrap();
        assert_eq!(res.corridors.len(), 1, "sidewalk corridor must survive 15 m roadway stub: {:?}", res.corridors);
        assert_eq!(res.corridors[0].street, "Grand Ave");
        assert!(
            res.corridors[0].length >= 290.0,
            "expected ~300 m sidewalk length, got {}",
            res.corridors[0].length
        );

        // CRITICAL-3: Dense multi-fragment wiggly corridor caps polylines <= 12 and vertices <= 400!
        let mut nodes = Vec::new();
        for k in 0..600 {
            let x = f64::from(k) * 5.0;
            let y = if k % 2 == 0 { 0.0 } else { 15.0 }; // 15 m zigzag defeats initial 3 m RDP
            nodes.push(pt(x, y));
        }
        let mut wnet = Network::new(&nodes);
        for k in 0..599u32 {
            wnet.edge(k, k + 1).way.name = 1;
        }
        // Add 20 disconnected short side branches of the same street name to test polyline cap <= 12.
        for b in 0..20 {
            let base = wnet.nodes.len() as u32;
            let x0 = f64::from(b) * 100.0;
            wnet.nodes.push(pt(x0, 50.0));
            wnet.flags.push(0);
            wnet.nodes.push(pt(x0 + 20.0, 50.0));
            wnet.flags.push(0);
            wnet.edge(base, base + 1).way.name = 1;
        }
        let mut wg = wnet.build();
        attach_strings(&mut wg, &["", "Zigzag Ave"]);
        let all_edges: Vec<u32> = (0..wg.n_edges() as u32).collect();
        let polys = chain_edges_to_polylines(&wg, &all_edges);
        assert!(polys.len() <= MAX_CORRIDOR_POLYLINES, "polylines {} > {}", polys.len(), MAX_CORRIDOR_POLYLINES);
        let total_v: usize = polys.iter().map(Vec::len).sum();
        assert!(total_v <= MAX_CORRIDOR_VERTICES, "vertices {total_v} > {MAX_CORRIDOR_VERTICES}");
    }

    #[test]
    fn discover_honors_cancellation_and_truncates_to_limit_deterministically() {
        // 6 distinct named streets radiating from origin (each >= 140 m) with varying intensity.
        let mut nodes = vec![pt(0.0, 0.0)];
        let mut street_names = vec![""];
        for i in 0..6 {
            let angle = (i as f64) * std::f64::consts::TAU / 6.0;
            nodes.push(pt(80.0 * angle.cos(), 80.0 * angle.sin()));
            nodes.push(pt(240.0 * angle.cos(), 240.0 * angle.sin()));
        }
        let mut net = Network::new(&nodes);
        for i in 0..6u32 {
            let mid = 1 + i * 2;
            let far = 2 + i * 2;
            net.edge(0, mid); // unnamed approach
            net.edge(mid, far).way.name = i + 1;
        }
        let mut g = net.build();
        for label in ["Alpha St", "Beta St", "Gamma St", "Delta St", "Epsilon St", "Zeta St"] {
            street_names.push(label);
        }
        attach_strings(&mut g, &street_names);
        // Assign strictly increasing vibrant nibbles (8..=13) to edges 1, 3, 5, 7, 9, 11.
        let scores: Vec<(u32, &[u8])> = vec![(1, &[8]), (3, &[9]), (5, &[10]), (7, &[11]), (9, &[12]), (11, &[13])];
        crate::test_support::attach_character(&mut g, &["vibrant"], &scores);

        let m = Metric::new(&g, Params::builtin("walk-direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let q = CorridorsQuery {
            max_duration_s: 600.0,
            theme_slots: vec![(0, "vibrant".into())],
            tod_weights: None,
            limit: 2,
        };
        let mut tree = Tree::new(&g);
        let res = discover(&g, &m, &src, &mut tree, &q).unwrap();
        assert_eq!(res.corridors.len(), 2);
        assert_eq!(res.corridors[0].street, "Zeta St");
        assert_eq!(res.corridors[1].street, "Epsilon St");
        assert!(!res.corridors[0].geometry.is_empty());
        assert!(!res.corridors[1].geometry.is_empty());

        // Pre-cancelled control aborts cleanly with SearchStopped::Cancelled.
        tree.control.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(discover(&g, &m, &src, &mut tree, &q).unwrap_err(), SearchStopped::Cancelled);
    }
}
