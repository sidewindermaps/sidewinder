//! Snapping a point to the network: the nearest stretch the rider can use,
//! never a motorway, a trunk road or a tunnel (a client's snap_preventions),
//! and never an island of under 200 usable stretches, where no route could
//! start or end (`MIN_NETWORK_EDGES`). Islands are worked out
//! for bikes and for walkers separately: a footpath network can be cut off
//! for one and not the other.
//!
//! The index is a packed tree of boxes over runs of 16 consecutive stretches.
//! Stretches are numbered along a Hilbert curve (sidewinder-build), so a run is a
//! small patch of map. The boxes, level by level, and the islands are worked
//! out when the graph is saved and kept in its file, used in place: nothing
//! to rebuild when a server starts, and about 1 byte of memory per stretch.

use crate::cost::{self, Metric};
use crate::geo::{haversine, interpolate, to_deg};
use crate::graph::{self, Graph};
use crate::kinds::RoadClass;
use crate::search::Snap;
use crate::sections::MappedSlice;
use anyhow::{Context, Result, ensure};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

const LEAF: usize = 16;
const FANOUT: usize = 16;
/// Islands under this many usable stretches are never snapped to.
pub const MIN_NETWORK_EDGES: u32 = 200;
const MAGIC: u32 = 0x32504e53; // "SNP2"

/// The visible kind of way a map tap selected. Tracks can be drawn as rough
/// roads or as designated bike trails, so either kind can select one.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapKind {
    Street,
    Path,
}

impl SnapKind {
    pub fn matches(self, rc: RoadClass) -> bool {
        match self {
            Self::Street => !rc.is_path() || rc == RoadClass::Track,
            Self::Path => rc.is_path(),
        }
    }
}

/// A box in OSM's units (1e-7 degrees): west, south, east, north.
type BoxI = [i32; 4];

pub struct Snapper {
    /// levels[0] has a box per run of LEAF stretches; the last level is the root.
    levels: Vec<MappedSlice<BoxI>>,
    /// A bit per stretch: on an island too small to route from, by bike and on foot.
    island_bike: MappedSlice<u32>,
    island_foot: MappedSlice<u32>,
    n_edges: usize,
}

/// The tree and islands, as the words a graph file keeps (section "snap").
pub fn build_index(g: &Graph) -> Vec<u32> {
    let n = g.n_edges();
    let mut levels: Vec<Vec<BoxI>> = Vec::new();
    let leaves: Vec<BoxI> = (0..n.div_ceil(LEAF))
        .map(|run| {
            let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
            for e in run * LEAF..((run + 1) * LEAF).min(n) {
                for p in g.edge_points(e) {
                    b = [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])];
                }
            }
            b
        })
        .collect();
    levels.push(leaves);
    while levels.last().unwrap().len() > 1 {
        let below = levels.last().unwrap();
        let up: Vec<BoxI> = below
            .chunks(FANOUT)
            .map(|kids| {
                kids.iter().fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, b| {
                    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
                })
            })
            .collect();
        levels.push(up);
    }
    let mut words: Vec<u32> = vec![MAGIC, n as u32, levels.len() as u32];
    words.extend(levels.iter().map(|l| l.len() as u32));
    for l in &levels {
        for b in l {
            words.extend(b.iter().map(|&v| v as u32));
        }
    }
    words.extend(islands(g, cost::bike_usable, crate::kinds::N_BLOCKS_BIKE));
    words.extend(islands(g, cost::foot_usable, crate::kinds::N_BLOCKS_FOOT));
    words
}

/// Stretches on islands of under MIN_NETWORK_EDGES, among those `can` lets someone use.
/// A junction with a barrier closed to them (`blocks`, such as a private gate)
/// joins nothing, as the search can't pass it (barriers split connectivity).
fn islands(g: &Graph, can: fn(&Graph, u32) -> bool, blocks: u16) -> Vec<u32> {
    let n = g.n_nodes();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(parent: &mut [u32], mut x: u32) -> u32 {
        while parent[x as usize] != x {
            parent[x as usize] = parent[parent[x as usize] as usize];
            x = parent[x as usize];
        }
        x
    }
    let usable = |e: usize| can(g, (e * 2) as u32) || can(g, (e * 2 + 1) as u32);
    let open = |v: u32| g.node_flags[v as usize] & u32::from(blocks) == 0;
    for e in 0..g.n_edges() {
        let he = g.hot_edge(e);
        let (a, b) = (he.from, he.to);
        if usable(e) && open(a) && open(b) {
            let (a, b) = (find(&mut parent, a), find(&mut parent, b));
            if a != b {
                parent[a as usize] = b;
            }
        }
    }
    // Each usable stretch's island, by an open end. NONE: unusable, or closed
    // at both ends (an island of its own).
    const NONE: u32 = u32::MAX;
    let roots: Vec<u32> = (0..g.n_edges())
        .map(|e| {
            let he = g.hot_edge(e);
            let end = [he.from, he.to].into_iter().find(|&v| open(v));
            match end {
                Some(v) if usable(e) => find(&mut parent, v),
                _ => NONE,
            }
        })
        .collect();
    let mut size = vec![0u32; n];
    for &root in &roots {
        if root != NONE {
            size[root as usize] += 1;
        }
    }
    let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
    for e in 0..g.n_edges() {
        let small = if roots[e] == NONE {
            usable(e)
        } else {
            size[roots[e] as usize] < MIN_NETWORK_EDGES
        };
        if small {
            bits[e / 32] |= 1 << (e % 32);
        }
    }
    bits
}

#[derive(Clone, Copy, Debug)]
struct Item {
    d: f64,
    level: u32,
    idx: u32,
}
impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.d.total_cmp(&o.d) == Ordering::Equal
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        o.d.total_cmp(&self.d)
    }
}

impl Snapper {
    /// Validates raw `snap` section bytes against `expected_edges` without
    /// panicking on truncated, misaligned, or overflowing inputs.
    pub fn validate_bytes(bytes: &[u8], expected_edges: usize) -> Result<()> {
        let words: &[u32] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
        Self::validate_words(words, expected_edges).map(|_| ())
    }

    fn validate_words(w: &[u32], expected_edges: usize) -> Result<(usize, Vec<usize>, usize)> {
        ensure!(w.len() >= 3 && w[0] == MAGIC, "invalid snap index header");
        let n_edges = w[1] as usize;
        ensure!(n_edges == expected_edges, "snap index edge count {n_edges} != graph edges {expected_edges}");
        let n_levels = w[2] as usize;
        ensure!((1..=64).contains(&n_levels), "invalid snap level count {n_levels}");
        let header_end = 3usize.checked_add(n_levels).context("snap header overflows")?;
        ensure!(header_end <= w.len(), "truncated snap level header");
        let lens: Vec<usize> = w[3..header_end].iter().map(|&l| l as usize).collect();
        let mut expected_len = n_edges.div_ceil(LEAF);
        for (lvl, &len) in lens.iter().enumerate() {
            ensure!(len == expected_len, "snap level {lvl} length {len} != expected {expected_len}");
            if lvl + 1 < n_levels {
                ensure!(len > 1, "snap has excess levels after root");
                expected_len = len.div_ceil(FANOUT);
            } else {
                ensure!(len <= 1, "snap root level has {len} entries (expected <= 1)");
            }
        }
        let mut at = header_end;
        for &len in &lens {
            let box_words = len.checked_mul(4).context("snap box count overflows")?;
            at = at.checked_add(box_words).context("snap offset overflows")?;
            ensure!(at <= w.len(), "truncated snap level data");
        }
        let bits = n_edges.div_ceil(32);
        let island_words = bits.checked_mul(2).context("snap island word count overflows")?;
        let end = at.checked_add(island_words).context("snap end offset overflows")?;
        ensure!(end == w.len(), "snap index length {} != expected {end}", w.len());
        Ok((header_end, lens, at))
    }

    /// Parses and validates raw `snap` section bytes into a `Snapper`, copying
    /// into owned slices when not `'static`.
    pub fn try_from_bytes(bytes: &[u8], expected_edges: usize) -> Result<Snapper> {
        let words: &[u32] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
        let (header_end, lens, islands_at) = Self::validate_words(words, expected_edges)?;
        let mut at = header_end;
        let mut levels = Vec::with_capacity(lens.len());
        for len in lens {
            let slice: &[BoxI] = bytemuck::try_cast_slice(&words[at..at + len * 4]).map_err(|e| anyhow::anyhow!("snap level cast: {e:?}"))?;
            levels.push(MappedSlice::from_vec(slice.to_vec()));
            at += len * 4;
        }
        let bits = expected_edges.div_ceil(32);
        Ok(Snapper {
            levels,
            island_bike: MappedSlice::from_vec(words[islands_at..islands_at + bits].to_vec()),
            island_foot: MappedSlice::from_vec(words[islands_at + bits..islands_at + 2 * bits].to_vec()),
            n_edges: expected_edges,
        })
    }

    fn try_from_static_words(w: &'static [u32], expected_edges: usize) -> Result<Snapper> {
        let (header_end, lens, islands_at) = Self::validate_words(w, expected_edges)?;
        let mut at = header_end;
        let mut levels = Vec::with_capacity(lens.len());
        for len in lens {
            let slice: &'static [BoxI] = bytemuck::try_cast_slice(&w[at..at + len * 4]).map_err(|e| anyhow::anyhow!("snap level cast: {e:?}"))?;
            levels.push(MappedSlice::from_static(slice));
            at += len * 4;
        }
        let bits = expected_edges.div_ceil(32);
        Ok(Snapper {
            levels,
            island_bike: MappedSlice::from_static(&w[islands_at..islands_at + bits]),
            island_foot: MappedSlice::from_static(&w[islands_at + bits..islands_at + 2 * bits]),
            n_edges: expected_edges,
        })
    }

    /// The graph's own validated index when present; otherwise builds one in
    /// owned memory (without leaking).
    pub fn try_new(g: &Graph) -> Result<Snapper> {
        if g.snap.is_empty() {
            let words = build_index(g);
            Self::try_from_bytes(bytemuck::cast_slice(&words), g.n_edges())
        } else {
            let words: &'static [u32] = bytemuck::try_cast_slice(g.snap).map_err(|e| anyhow::anyhow!("snap alignment/length: {e:?}"))?;
            Self::try_from_static_words(words, g.n_edges())
        }
    }

    /// The graph's own index when its file has one; otherwise worked out now.
    pub fn new(g: &Graph) -> Snapper {
        Self::try_new(g).expect("a snapping index matching its graph")
    }

    pub fn on_island(&self, e: u32, foot: bool) -> bool {
        let bits: &[u32] = if foot { &self.island_foot } else { &self.island_bike };
        bits[e as usize / 32] & (1 << (e % 32)) != 0
    }

    /// A stretch on a car island (`car_islands`, strongly connected, from
    /// the build): too small, or a one-way or ban trap, to drive from.
    pub fn on_car_island(g: &Graph, e: u32) -> bool {
        g.car_islands.get(e as usize / 32).is_some_and(|bits| bits & (1 << (e % 32)) != 0)
    }

    /// Whether a stretch is on an island too small to route from under this
    /// model. A stretch outside every area keeps today's island; one in an
    /// area, under a view that opens private streets, takes the opened
    /// network's (#92).
    fn islanded(&self, g: &Graph, m: &Metric, e: u32) -> bool {
        if m.rider_view().is_some() && crate::rider_ends::area_of(g, e, m.p.foot).is_some() {
            crate::rider_ends::islanded(g, e, m.p.foot)
        } else {
            self.on_island(e, m.p.foot)
        }
    }

    fn snappable(&self, g: &Graph, m: &Metric, e: u32) -> bool {
        if m.is_car() {
            // A drive starts and ends on a street: trunks are streets in much
            // of the world, but not motorways or their ramps, tunnels or
            // ferries; and never on a car island, so the next street is tried.
            let wi = g.way_hot_of(e * 2);
            return (m.usable(e * 2) || m.usable(e * 2 + 1))
                && !Self::on_car_island(g, e)
                && wi.rc() != RoadClass::Motorway
                && !wi.has(graph::W_TUNNEL)
                && !wi.has(graph::W_FERRY);
        }
        // A view that opens private streets (#92) snaps to them too, and
        // judges islands on the network it opens.
        let opened = m.rider_view().is_some();
        let usable = if m.p.alleycat {
            cost::bike_usable(g, e * 2)
                || cost::bike_usable(g, e * 2 + 1)
                || (opened && (cost::opened_bike_usable(g, e * 2) || cost::opened_bike_usable(g, e * 2 + 1)))
        } else {
            m.usable(e * 2) || m.usable(e * 2 + 1)
        };
        if self.islanded(g, m, e) || !usable {
            return false;
        }
        let wi = g.way_hot_of(e * 2);
        !matches!(wi.rc(), RoadClass::Motorway | RoadClass::Trunk) && !wi.has(graph::W_TUNNEL) && !wi.has(graph::W_FERRY)
    }

    /// Every model-usable stretch whose geometry passes within `radius`
    /// metres. Unlike endpoint snapping, this includes tunnels, ferries,
    /// small islands and Alleycat-only ways. No access or snap rules change.
    pub fn within_radius(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<u32> {
        if self.levels.is_empty() || self.n_edges == 0 || !p[0].is_finite() || !p[1].is_finite() || !radius.is_finite() || radius < 0.0 {
            return Vec::new();
        }
        let kx = p[1].to_radians().cos() * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let (qx, qy) = (p[0] * 1e7, p[1] * 1e7);
        if !qx.is_finite() || !qy.is_finite() {
            return Vec::new();
        }
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        let mut found = Vec::new();
        while let Some((level, idx)) = pending.pop() {
            let b = &self.levels[level][idx];
            let gap = |x: f64| (b[0] as f64 - x).max(x - b[2] as f64).max(0.0);
            // A stored box spanning more than half the world can contain
            // a short-arc segment crossing the date line outside its numeric
            // longitude interval. It cannot safely prune longitude at all.
            let dx = if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
                0.0
            } else {
                gap(qx).min(gap(qx - 3.6e9)).min(gap(qx + 3.6e9)) * kx
            };
            let dy = (b[1] as f64 - qy).max(qy - b[3] as f64).max(0.0) * ky;
            if dx.hypot(dy) > radius {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    let e = e as u32;
                    if (m.usable(e * 2) || m.usable(e * 2 + 1)) && nearest_segment(g, e, qx, qy, kx, ky).is_some_and(|(d, _, _)| d <= radius) {
                        found.push(e);
                    }
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
        found.sort_unstable();
        found
    }

    /// Every model-usable stretch (either direction) whose line passes within
    /// `radius` metres, with the nearest point on each, nearest first (ties
    /// by stretch). As `within_radius`, it keeps tunnels, ferries and small
    /// islands: for laying a line onto the graph (`matching`), not choosing
    /// where a route starts.
    pub fn near(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<Candidate> {
        if self.levels.is_empty() || self.n_edges == 0 || !p[0].is_finite() || !p[1].is_finite() || !radius.is_finite() || radius < 0.0 {
            return Vec::new();
        }
        let kx = p[1].to_radians().cos() * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let (qx, qy) = (p[0] * 1e7, p[1] * 1e7);
        if !qx.is_finite() || !qy.is_finite() {
            return Vec::new();
        }
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        let mut found: Vec<(f64, u32, u32, f64)> = Vec::new();
        while let Some((level, idx)) = pending.pop() {
            let b = &self.levels[level][idx];
            let gap = |x: f64| (b[0] as f64 - x).max(x - b[2] as f64).max(0.0);
            let dx = if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
                0.0
            } else {
                gap(qx).min(gap(qx - 3.6e9)).min(gap(qx + 3.6e9)) * kx
            };
            let dy = (b[1] as f64 - qy).max(qy - b[3] as f64).max(0.0) * ky;
            if dx.hypot(dy) > radius {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    let e = e as u32;
                    if let Some((d, seg, t)) = nearest_segment(g, e, qx, qy, kx, ky)
                        && d <= radius
                        && (m.usable(e * 2) || m.usable(e * 2 + 1))
                    {
                        found.push((d, e, seg, t));
                    }
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
        found.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        found
            .into_iter()
            .map(|(d, e, seg, t)| Candidate {
                edge: e,
                seg,
                t,
                frac: share(g, e, seg, t),
                dist_m: d as f32,
            })
            .collect()
    }

    /// The stretches a route could pass a point on (#135, `crate::pass`):
    /// every stretch the model can ride (either way) whose line comes within
    /// `radius` metres of `p`, sorted, each with the shares of it (as
    /// `Snap::frac` counts, from its first junction) that do, in order. On
    /// the same local flat measure as snapping. Not a tunnel or a ferry,
    /// where a rider can't see the point, nor a small island no route
    /// reaches (the islands snapping keeps off).
    pub fn passing(&self, g: &Graph, m: &Metric, p: [f64; 2], radius: f64) -> Vec<(u32, Vec<(f64, f64)>)> {
        if self.levels.is_empty() || self.n_edges == 0 || !p[0].is_finite() || !p[1].is_finite() || !radius.is_finite() || radius < 0.0 {
            return Vec::new();
        }
        let kx = p[1].to_radians().cos() * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let (qx, qy) = (p[0] * 1e7, p[1] * 1e7);
        if !qx.is_finite() || !qy.is_finite() {
            return Vec::new();
        }
        let top = self.levels.len() - 1;
        let mut pending: Vec<_> = (0..self.levels[top].len()).map(|i| (top, i)).collect();
        let mut found = Vec::new();
        while let Some((level, idx)) = pending.pop() {
            let b = &self.levels[level][idx];
            let gap = |x: f64| (b[0] as f64 - x).max(x - b[2] as f64).max(0.0);
            // As `within_radius`: a box spanning more than half the world
            // can't prune longitude.
            let dx = if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
                0.0
            } else {
                gap(qx).min(gap(qx - 3.6e9)).min(gap(qx + 3.6e9)) * kx
            };
            let dy = (b[1] as f64 - qy).max(qy - b[3] as f64).max(0.0) * ky;
            if dx.hypot(dy) > radius {
                continue;
            }
            if level == 0 {
                for e in idx * LEAF..((idx + 1) * LEAF).min(self.n_edges) {
                    let e = e as u32;
                    if !(m.usable(e * 2) || m.usable(e * 2 + 1)) || self.islanded(g, m, e) {
                        continue;
                    }
                    let wi = g.way_hot_of(e * 2);
                    if wi.has(graph::W_TUNNEL) || wi.has(graph::W_FERRY) {
                        continue;
                    }
                    let spans = spans_within(g, e, qx, qy, kx, ky, radius);
                    if !spans.is_empty() {
                        found.push((e, spans));
                    }
                }
            } else {
                pending.extend((idx * FANOUT..((idx + 1) * FANOUT).min(self.levels[level - 1].len())).map(|i| (level - 1, i)));
            }
        }
        found.sort_unstable_by_key(|x| x.0);
        found
    }

    /// The nearest usable stretch within `max_m` metres.
    pub fn snap(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64) -> Option<Snap> {
        self.snap_filtered(g, m, p, max_m, &|_| true)
    }

    /// A map-selected kind of way, under the ordinary endpoint rules. The
    /// returned projection must stay put when /route snaps it without a kind.
    /// In particular, a class filter cannot bypass the closed-gate heuristic.
    pub fn snap_kind(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, kind: Option<SnapKind>) -> Option<Snap> {
        let snapped = self.snap_filtered(g, m, p, max_m, &|e| kind.is_none_or(|kind| kind.matches(g.way_hot_of(e * 2).rc())))?;
        let routed = self.snap(g, m, snapped.point, crate::plan::SNAP_M)?;
        if haversine(snapped.point, routed.point) > 0.01 || kind.is_some_and(|kind| !kind.matches(g.way_hot_of(routed.edge * 2).rc())) {
            return None;
        }
        Some(snapped)
    }

    /// Where a trip to `p` ends when some stretches are preferred: the
    /// nearest stretch `prefer` keeps within `prefer_m` metres (a street by
    /// its name, say), under the ordinary endpoint rules, when routing's own
    /// snap (`snap` within `SNAP_M`) keeps that point where it is; else the
    /// ordinary snap within `max_m`. The flag says whether the preferred
    /// stretch was taken. A route sent to the point ends there, unmoved.
    pub fn snap_preferring(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, prefer_m: f64, prefer: &dyn Fn(u32) -> bool) -> Option<(Snap, bool)> {
        if let Some(s) = self.snap_filtered(g, m, p, prefer_m.min(max_m), prefer)
            && self
                .snap(g, m, s.point, crate::plan::SNAP_M)
                .is_some_and(|routed| haversine(routed.point, s.point) <= 0.01)
        {
            return Some((s, true));
        }
        self.snap(g, m, p, max_m).map(|s| (s, false))
    }

    /// A leg's ends moved off the islands they're shut in (#99), when its
    /// search found no way through: an end whose piece of the map (the
    /// stretches `search` can use, either way, joined at junctions it can
    /// pass) has fewer than `ISLAND_MAX_EDGES` stretches and doesn't hold the
    /// other end is snapped again, under `snap` (the model points are placed
    /// with), to the nearest stretch outside every such piece within
    /// `ISLAND_MOVE_M` of the point asked for. `a` moves only when `move_a`
    /// (a stop shared with the leg before stays where that leg ended). None
    /// when neither end moves; a moved end's `dist_m` is from the point asked.
    pub fn off_islands(&self, g: &Graph, snap: &Metric, search: &Metric, a: &Snap, b: &Snap, move_a: bool) -> Option<(Snap, Snap)> {
        let shut_in = |s: &Snap, other: &Snap| island_of(g, search, s.edge).filter(|piece| !piece.contains(&other.edge));
        let moved = |s: &Snap, other: &Snap, piece| self.off_island(g, snap, search, s.original.unwrap_or(s.point), other.edge, piece);
        let na = if move_a { shut_in(a, b).and_then(|piece| moved(a, b, piece)) } else { None };
        let nb = shut_in(b, a).and_then(|piece| moved(b, a, piece));
        if na.is_none() && nb.is_none() {
            return None;
        }
        Some((na.unwrap_or(*a), nb.unwrap_or(*b)))
    }

    /// The nearest snap to `p` off `piece`, within `ISLAND_MOVE_M`, on a
    /// large piece (`island_of`) or the one holding stretch `other`; other
    /// small pieces found on the way are passed over.
    fn off_island(&self, g: &Graph, snap: &Metric, search: &Metric, p: [f64; 2], other: u32, mut piece: HashSet<u32>) -> Option<Snap> {
        for _ in 0..ISLAND_TRIES {
            let s = self.snap_filtered(g, snap, p, ISLAND_MOVE_M, &|e| !piece.contains(&e))?;
            match island_of(g, search, s.edge) {
                Some(small) if !small.contains(&other) => piece.extend(small),
                _ => return Some(s),
            }
        }
        None
    }

    fn snap_filtered(&self, g: &Graph, m: &Metric, p: [f64; 2], max_m: f64, keep: &dyn Fn(u32) -> bool) -> Option<Snap> {
        if self.levels.is_empty() || self.n_edges == 0 || !p[0].is_finite() || !p[1].is_finite() || !max_m.is_finite() || max_m < 0.0 {
            return None;
        }
        // Metres per OSM unit (1e-7 degrees), around the point.
        let kx = p[1].to_radians().cos() * 111_320.0 * 1e-7;
        let ky = 110_540.0 * 1e-7;
        let (qx, qy) = (p[0] * 1e7, p[1] * 1e7);
        if !qx.is_finite() || !qy.is_finite() {
            return None;
        }
        let box_d = |b: &BoxI| {
            // Boxes stay in the stored coordinate range. The query can be
            // beside either side of one, across the date line.
            let gap = |x: f64| (b[0] as f64 - x).max(x - b[2] as f64).max(0.0);
            // Old SNP2 boxes can enclose the numeric endpoints but exclude
            // the short arc through +/-180. As in within_radius, retain such
            // boxes and let the wrapped segment projection decide proximity.
            let dx = if i64::from(b[2]) - i64::from(b[0]) > 1_800_000_000 {
                0.0
            } else {
                gap(qx).min(gap(qx - 3.6e9)).min(gap(qx + 3.6e9)) * kx
            };
            let dy = (b[1] as f64 - qy).max(qy - b[3] as f64).max(0.0) * ky;
            (dx * dx + dy * dy).sqrt()
        };
        let top = self.levels.len() - 1;
        let mut heap = BinaryHeap::new();
        for (i, b) in self.levels[top].iter().enumerate() {
            heap.push(Item {
                d: box_d(b),
                level: top as u32,
                idx: i as u32,
            });
        }
        // The nearest, and the others within SHUT_IN_ALT_M of it, in case the
        // nearest is shut in (`shut_in`).
        let mut found: Vec<(f64, (u32, u32, f64))> = Vec::new();
        let nearest = |found: &[(f64, (u32, u32, f64))]| found.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
        while let Some(Item { d, level, idx }) = heap.pop() {
            if d > max_m || d > nearest(&found) + SHUT_IN_ALT_M {
                break;
            }
            if level == 0 {
                let first = idx as usize * LEAF;
                for e in first..(first + LEAF).min(self.n_edges) {
                    let Some((dist, seg, t)) = nearest_segment(g, e as u32, qx, qy, kx, ky) else {
                        continue;
                    };
                    if dist > max_m || dist > nearest(&found) + SHUT_IN_ALT_M || !self.snappable(g, m, e as u32) || !keep(e as u32) {
                        continue;
                    }
                    found.push((dist, (e as u32, seg, t)));
                }
            } else {
                let below = &self.levels[level as usize - 1];
                let first = idx as usize * FANOUT;
                for k in first..(first + FANOUT).min(below.len()) {
                    heap.push(Item {
                        d: box_d(&below[k]),
                        level: level - 1,
                        idx: k as u32,
                    });
                }
            }
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        let nearest_d = found.first()?.0;
        found.retain(|c| c.0 <= nearest_d + SHUT_IN_ALT_M);
        let (dist, (e, seg, t)) = found[shut_in(g, m, &found)];
        Some(Snap {
            original: Some(p),
            ..snap_at(g, e, seg, t, dist)
        })
    }
}

/// A piece of the map with fewer stretches than this, cut off from a leg's
/// other end, is an island the end is moved off (#99). The largest pieces
/// apart from the main network: Missouri's 351 stretches, Illinois's 939
/// (O'Hare's terminals), California's 3,834 (DECISIONS, 2026-11-13).
pub const ISLAND_MAX_EDGES: usize = 5_000;
/// How far from the point asked for a moved end may be, metres: as far as
/// any point may snap (`plan::SNAP_M`).
pub const ISLAND_MOVE_M: f64 = crate::plan::SNAP_M;
/// How many pieces a moved end tries before giving up.
const ISLAND_TRIES: usize = 4;

/// The stretches of the piece of the map holding `e`, when it has fewer than
/// `ISLAND_MAX_EDGES`: those `m` can use either way, joined at junctions it
/// can pass. None for a larger piece (the main network, as a rule).
pub fn island_of(g: &Graph, m: &Metric, e: u32) -> Option<HashSet<u32>> {
    let usable = |de: u32| m.usable(de) || m.usable(de ^ 1);
    let mut edges = HashSet::from([e]);
    let mut seen = HashSet::new();
    let he = g.hot_edge(e as usize);
    let mut stack = vec![he.from, he.to];
    while let Some(v) = stack.pop() {
        if !seen.insert(v) || !m.passable(v) {
            continue;
        }
        for &de in g.out_arcs(v) {
            if usable(de) && edges.insert(de >> 1) {
                if edges.len() >= ISLAND_MAX_EDGES {
                    return None;
                }
                stack.push(g.head(de));
            }
        }
    }
    Some(edges)
}

/// Another stretch this much further than the nearest may be taken instead
/// when a barrier shuts the nearest off from it, metres.
const SHUT_IN_ALT_M: f64 = 30.0;
/// How far along the streets the two must fail to meet, metres.
const SHUT_IN_REACH_M: f64 = 300.0;
/// How close they are along the streets once barriers are ignored, metres.
const SHUT_IN_NEAR_M: f64 = 60.0;

/// Which candidate to snap to: the nearest, unless a barrier closed to this
/// traveller shuts it off from another candidate within 30 m more of the
/// point, on the side with more streets: a courtyard behind a gate a route
/// can only enter the long way round (Moscow, a courtyard off Pyatnitskaya
/// behind a `bicycle=no` gate: 7.4 km instead of 3.9). Shut off means the
/// two meet within 60 m along the streets when barriers are ignored, and not
/// within 300 m when they're respected. Two stretches apart for other reasons
/// (a river, a bridge above a path) aren't, and keep the nearest.
fn shut_in(g: &Graph, m: &Metric, found: &[(f64, (u32, u32, f64))]) -> usize {
    if found.len() < 2 {
        return 0;
    }
    let near = found[0].1.0;
    // Most points have no barrier closed to them near: one small search says so.
    let (_, close, barrier) = surroundings(g, m, near, SHUT_IN_NEAR_M, false);
    if !barrier {
        return 0;
    }
    let (near_len, reached, _) = surroundings(g, m, near, SHUT_IN_REACH_M, true);
    for (i, c) in found.iter().enumerate().skip(1) {
        let e = c.1.0;
        if reached.contains(&e) {
            return 0; // the nearest meets the others nearby
        }
        if close.contains(&e) && surroundings(g, m, e, SHUT_IN_REACH_M, true).0 > near_len {
            return i;
        }
    }
    0
}

/// The length of the streets this traveller can reach within `reach_m` of an
/// edge's ends, those edges, and whether a barrier closed to them was met;
/// without passing such a barrier, when `barriers`.
fn surroundings(g: &Graph, m: &Metric, e: u32, reach_m: f64, barriers: bool) -> (f64, std::collections::HashSet<u32>, bool) {
    use std::collections::{HashMap, HashSet};
    let usable = |de: u32| m.usable(de) || m.usable(de ^ 1);
    let mut dist: HashMap<u32, f64> = HashMap::new();
    let mut heap = BinaryHeap::new();
    let he = g.hot_edge(e as usize);
    for v in [he.from, he.to] {
        dist.insert(v, 0.0);
        heap.push(Item { d: 0.0, level: 0, idx: v });
    }
    let mut edges = HashSet::from([e]);
    let mut length = f64::from(he.len);
    let mut barrier = false;
    while let Some(Item { d, idx: v, .. }) = heap.pop() {
        if d > dist.get(&v).copied().unwrap_or(f64::INFINITY) {
            continue;
        }
        if !m.passable(v) {
            barrier = true;
            if barriers {
                continue;
            }
        }
        for &de in g.out_arcs(v) {
            if !usable(de) {
                continue;
            }
            let len = f64::from(g.edge_len((de >> 1) as usize));
            if edges.insert(de >> 1) {
                length += len;
            }
            let (u, nd) = (g.head(de), d + len);
            if nd <= reach_m && nd < dist.get(&u).copied().unwrap_or(f64::INFINITY) {
                dist.insert(u, nd);
                heap.push(Item { d: nd, level: 0, idx: u });
            }
        }
    }
    (length, edges, barrier)
}

/// The nearest segment of an edge to a point, all in OSM units scaled by
/// (kx, ky) metres: (metres, segment, how far along it).
#[inline]
fn nearest_segment(g: &Graph, e: u32, qx: f64, qy: f64, kx: f64, ky: f64) -> Option<(f64, u32, f64)> {
    let pts = g.edge_points(e as usize);
    let mut best: Option<(f64, u32, f64)> = None;
    for (i, w) in pts.windows(2).enumerate() {
        let (ax, ay) = (w[0][0] as f64 * kx, w[0][1] as f64 * ky);
        let (mut bx, by) = (w[1][0] as f64 * kx, w[1][1] as f64 * ky);
        let (mut px, py) = (qx * kx, qy * ky);
        // Unwrap about the segment's start, preserving ordinary arithmetic.
        let (dx, dq) = (w[1][0] as f64 - w[0][0] as f64, qx - w[0][0] as f64);
        if dx > 1.8e9 || dx <= -1.8e9 || dq > 1.8e9 || dq <= -1.8e9 {
            bx = ax + crate::geo::longitude_delta(to_deg(w[0][0]), to_deg(w[1][0])) * 1e7 * kx;
            px = ax + crate::geo::longitude_delta(to_deg(w[0][0]), qx * 1e-7) * 1e7 * kx;
        }
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 {
            (((px - ax) * vx + (py - ay) * vy) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d2 = (px - ax - t * vx).powi(2) + (py - ay - t * vy).powi(2);
        if best.is_none_or(|b| d2 < b.0) {
            best = Some((d2, i as u32, t));
        }
    }
    best.map(|(d2, i, t)| (d2.sqrt(), i, t))
}

/// The shares of an edge (as `Snap::frac` counts) whose line is within
/// `radius` metres of a point, on `nearest_segment`'s measure: per segment,
/// where the segment crosses the circle, joined where they meet.
fn spans_within(g: &Graph, e: u32, qx: f64, qy: f64, kx: f64, ky: f64, radius: f64) -> Vec<(f64, f64)> {
    let pts = g.edge_points(e as usize);
    let len = |w: &[[i32; 2]]| haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    let total: f64 = pts.windows(2).map(len).sum::<f64>().max(1e-9);
    let mut before = 0.0;
    let mut out: Vec<(f64, f64)> = Vec::new();
    for w in pts.windows(2) {
        let (ax, ay) = (w[0][0] as f64 * kx, w[0][1] as f64 * ky);
        let (mut bx, by) = (w[1][0] as f64 * kx, w[1][1] as f64 * ky);
        let (mut px, py) = (qx * kx, qy * ky);
        let (dx, dq) = (w[1][0] as f64 - w[0][0] as f64, qx - w[0][0] as f64);
        if dx > 1.8e9 || dx <= -1.8e9 || dq > 1.8e9 || dq <= -1.8e9 {
            bx = ax + crate::geo::longitude_delta(to_deg(w[0][0]), to_deg(w[1][0])) * 1e7 * kx;
            px = ax + crate::geo::longitude_delta(to_deg(w[0][0]), qx * 1e-7) * 1e7 * kx;
        }
        // |a + t v - p|^2 <= r^2, for t in [0, 1].
        let (vx, vy) = (bx - ax, by - ay);
        let (wx, wy) = (ax - px, ay - py);
        let a = vx * vx + vy * vy;
        let b = 2.0 * (wx * vx + wy * vy);
        let c = wx * wx + wy * wy - radius * radius;
        let span = if a <= 0.0 {
            (c <= 0.0).then_some((0.0, 1.0))
        } else {
            let disc = b * b - 4.0 * a * c;
            (disc >= 0.0)
                .then(|| {
                    let root = disc.sqrt();
                    (((-b - root) / (2.0 * a)).max(0.0), ((-b + root) / (2.0 * a)).min(1.0))
                })
                .filter(|(t0, t1)| t0 <= t1)
        };
        let here = len(w);
        if let Some((t0, t1)) = span {
            let (lo, hi) = ((before + here * t0) / total, (before + here * t1) / total);
            match out.last_mut() {
                Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
                _ => out.push((lo, hi)),
            }
        }
        before += here;
    }
    out
}

/// A stretch near a point (`Snapper::near`): where on it, and how far, kept
/// small; `snap_at` makes the snap.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub edge: u32,
    /// The segment of the stretch's line nearest the point, and how far along it.
    pub seg: u32,
    pub t: f64,
    /// How far along the whole stretch, as a share of its length (`Snap::frac`).
    pub frac: f64,
    pub dist_m: f32,
}

/// `snap_at`'s share of the whole edge, without its allocations: the same
/// sums in the same order.
fn share(g: &Graph, e: u32, seg: u32, t: f64) -> f64 {
    let pts = g.edge_points(e as usize);
    let len = |w: &[[i32; 2]]| haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    let total: f64 = pts.windows(2).map(len).sum::<f64>().max(1e-9);
    let before: f64 = pts.windows(2).take(seg as usize).map(len).sum();
    let here = pts.windows(2).nth(seg as usize).map_or(0.0, len);
    (before + here * t) / total
}

/// The snapped point at a segment's share `t`, with its share of the whole edge.
pub fn snap_at(g: &Graph, e: u32, seg: u32, t: f64, dist: f64) -> Snap {
    let pts: Vec<[f64; 2]> = g.edge_points(e as usize).iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
    let lens: Vec<f64> = pts.windows(2).map(|w| haversine(w[0], w[1])).collect();
    let total: f64 = lens.iter().sum::<f64>().max(1e-9);
    let before: f64 = lens[..seg as usize].iter().sum();
    let (a, b) = (pts[seg as usize], pts[seg as usize + 1]);
    let point = interpolate(a, b, t);
    Snap {
        edge: e,
        frac: (before + lens[seg as usize] * t) / total,
        point,
        seg,
        dist_m: dist as f32,
        original: None,
    }
}

#[cfg(test)]
mod tests {
    use super::Item;

    #[test]
    fn item_ord_is_a_strict_total_order_with_nan_and_signed_zero() {
        let vals = [f64::NAN, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1.0, f64::INFINITY];
        let mut items: Vec<Item> = vals.iter().enumerate().map(|(i, &d)| Item { d, level: 0, idx: i as u32 }).collect();
        items.sort();
        for i in 0..items.len() {
            for j in i..items.len() {
                assert!(items[i] <= items[j]);
                assert!(items[j] >= items[i]);
                if i == j {
                    assert_eq!(items[i], items[j]);
                }
            }
        }
    }
}
