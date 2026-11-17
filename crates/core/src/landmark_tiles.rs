//! Regional landmarks (L03, historical notes): a landmark set per
//! square of the map, for long legs in big regions, where one set round a
//! continent bounds a city's trips no better than the straight line.
//!
//! The map is cut into tiles of `tile_m` metres on a fixed grid: rows of
//! latitude, and each row's west-east width measured at its own middle
//! latitude, so a city's tile doesn't move when a region grows. A tile's box
//! is the tile plus `margin_m` all round. A leg uses the tile its midpoint is
//! in, so with legs shorter than twice the margin it starts well inside the
//! box.
//!
//! Each tile's landmarks cover its perimeter and dense interior. From each, a reverse Dijkstra over the
//! whole graph's turn states, in f64, up to a cost ceiling C, gives every
//! state's cost to the landmark clipped at C. Per junction in the box the
//! table keeps the minimum and the maximum over its arriving states. For any
//! legal path from v to t, min P(v) <= cost(v -> t) + max P(t), so
//! `min P(v) - max P(t)`, less one rounding step, never overestimates the
//! cost still to go, turns and crossings included. Values are kept in 16
//! bits at a step of C / 65,534, rounded down; a state the Dijkstra didn't
//! reach is at C, which the envelope allows for. Outside the box a junction
//! has no row and the landmarks contribute nothing (the straight line still
//! bounds it). The bound isn't consistent across the box's edge or between
//! junctions, so the search reopens directions (it does).

use crate::cost::{Metric, Params};
use crate::graph::Graph;
use crate::landmarks::{FAR, connected_middle, spread, turn_potentials};
use std::cmp::Ordering;
use std::collections::HashMap;

/// Tiles of 800 km with a 150 km margin, and a ceiling of 600,000 cost
/// units. 800 km over 600: 16% smaller on North America and Europe, fewer
/// Dijkstras, the same search work on SW US (MEASUREMENTS, "L03's tile size").
pub const TILE_M: f64 = 800_000.0;
pub const MARGIN_M: f64 = 150_000.0;
pub const CEILING: f32 = 600_000.0;
/// Landmarks a tile.
pub const COUNT: usize = 8;
/// Landmarks used in one search: the ones that bound its start best.
const ACTIVE: usize = 4;

const M_PER_DEG_LAT: f64 = 110_540.0;
const M_PER_DEG_LON: f64 = 111_320.0;

/// A tile: its column and row in the grid.
pub type Key = (i32, i32);

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Grid {
    pub tile_m: f64,
    pub margin_m: f64,
    pub ceiling: f32,
}

impl Default for Grid {
    fn default() -> Self {
        Grid {
            tile_m: TILE_M,
            margin_m: MARGIN_M,
            ceiling: CEILING,
        }
    }
}

impl Grid {
    /// Metres west-east per degree of longitude in a row: at its middle latitude.
    fn row_scale(&self, row: i32) -> f64 {
        let middle = (f64::from(row) + 0.5) * self.tile_m / M_PER_DEG_LAT;
        middle.to_radians().cos().max(1e-6) * M_PER_DEG_LON
    }

    fn row(&self, lat: f64) -> i32 {
        (lat * M_PER_DEG_LAT / self.tile_m).floor() as i32
    }

    /// The tile a point is in.
    pub fn key(&self, p: [f64; 2]) -> Key {
        let row = self.row(p[1]);
        ((p[0] * self.row_scale(row) / self.tile_m).floor() as i32, row)
    }

    /// The tile a leg uses: the one its midpoint is in.
    pub fn key_of_leg(&self, a: [f64; 2], b: [f64; 2]) -> Key {
        let middle = (a[0] + b[0]) / 2.0;
        // Averaging first keeps reversal symmetric, including exactly ±180.
        let lon = if (b[0] - a[0]).abs() > 180.0 {
            crate::geo::wrap_longitude(middle + 180.0)
        } else {
            middle
        };
        self.key([lon, (a[1] + b[1]) / 2.0])
    }

    /// A tile's box, [west, south, east, north] in degrees: the tile and the margin.
    pub fn bbox(&self, (col, row): Key) -> [f64; 4] {
        let k = self.row_scale(row);
        [
            (f64::from(col) * self.tile_m - self.margin_m) / k,
            (f64::from(row) * self.tile_m - self.margin_m) / M_PER_DEG_LAT,
            (f64::from(col + 1) * self.tile_m + self.margin_m) / k,
            (f64::from(row + 1) * self.tile_m + self.margin_m) / M_PER_DEG_LAT,
        ]
    }

    /// Every tile whose box holds the point.
    fn boxes_holding(&self, p: [f64; 2], out: &mut Vec<Key>) {
        out.clear();
        let y = p[1] * M_PER_DEG_LAT;
        let first = ((y - self.margin_m) / self.tile_m).floor() as i32;
        let last = ((y + self.margin_m) / self.tile_m).floor() as i32;
        for row in first..=last {
            let x = p[0] * self.row_scale(row);
            for col in ((x - self.margin_m) / self.tile_m).floor() as i32..=((x + self.margin_m) / self.tile_m).floor() as i32 {
                let [w, s, e, n] = self.bbox((col, row));
                if p[0] >= w && p[0] < e && p[1] >= s && p[1] < n {
                    out.push((col, row));
                }
            }
        }
    }
}

/// The catalog count: the tiles with junctions in their own square, and each
/// one's box members, in junction order. It comes first, so every section's
/// size is known before the file is written.
pub struct Plan {
    pub grid: Grid,
    pub keys: Vec<Key>,
    pub members: Vec<Vec<u32>>,
}

impl Plan {
    pub fn new(g: &Graph, grid: Grid) -> Plan {
        let mut core: HashMap<Key, ()> = HashMap::new();
        let mut boxes: HashMap<Key, Vec<u32>> = HashMap::new();
        let mut holding = Vec::new();
        for v in 0..g.n_nodes() as u32 {
            let p = g.coord(v);
            core.insert(grid.key(p), ());
            grid.boxes_holding(p, &mut holding);
            for &k in &holding {
                boxes.entry(k).or_default().push(v);
            }
        }
        let mut keys: Vec<Key> = core.into_keys().filter(|k| boxes.contains_key(k)).collect();
        keys.sort_unstable();
        let members = keys.iter().map(|k| boxes.remove(k).unwrap_or_default()).collect();
        Plan { grid, keys, members }
    }

    /// Limit concurrency by a conservative tile workspace estimate. This is
    /// an admission budget, not an RSS/cgroup limit: graph mappings, cached
    /// metrics, plan memberships, allocator retention and file cache are shared
    /// or external to it. The heap allowance is not a worst-case graph bound.
    pub fn workers_for_memory(&self, g: &Graph, requested: usize, budget: u64) -> anyhow::Result<(usize, u64)> {
        let estimates = self
            .members
            .iter()
            .map(|m| tile_workspace_bytes(g.n_nodes(), g.n_edges(), g.via_states.len(), m.len()));
        admitted_workers(estimates.collect(), requested, budget)
    }

    /// Bytes of the three sections a tile's table takes: the box's bits, the
    /// rank directory and the rows.
    pub fn section_sizes(&self, i: usize) -> (u64, u64, u64) {
        let m = &self.members[i];
        let words = Index::words(m);
        (words as u64 * 8, words.div_ceil(RANK_WORDS) as u64 * 4, (m.len() * 2 * COUNT) as u64 * 2)
    }

    /// Box memberships in all, for the storage estimate.
    pub fn memberships(&self) -> usize {
        self.members.iter().map(Vec::len).sum()
    }
}

/// Peak payload allowance per tile: one f64 per directed/via state, one
/// bool per junction, a growing touched Vec<u32> (capacity < 2N), and its
/// collected (u32,f64,f64) envelopes (24N). Candidate rows: two u16 values
/// per member for twelve peripheral + two interior candidates. Add 32 MiB
/// for sampled selection (including Vec growth), and 1 GiB for the Dijkstra
/// heap, reachability stacks, indexes, mapping the saved rows and overhead.
/// Distances are NOT multiplied by the candidate count: candidates run serially.
fn tile_workspace_bytes(nodes: usize, edges: usize, via: usize, members: usize) -> u64 {
    (edges as u64)
        .saturating_mul(16)
        .saturating_add((via as u64).saturating_mul(8))
        .saturating_add((nodes as u64).saturating_mul(33))
        .saturating_add((members as u64).saturating_mul(56))
        .saturating_add(1056 * 1024 * 1024)
}

fn admitted_workers(mut estimates: Vec<u64>, requested: usize, budget: u64) -> anyhow::Result<(usize, u64)> {
    if estimates.is_empty() {
        return Ok((1, 0));
    }
    estimates.sort_unstable_by(|a, b| b.cmp(a));
    let mut total = 0u64;
    let mut workers = 0;
    for bytes in estimates.into_iter().take(requested.max(1)) {
        let Some(next) = total.checked_add(bytes).filter(|&n| n <= budget) else {
            break;
        };
        total = next;
        workers += 1;
    }
    anyhow::ensure!(
        workers > 0,
        "tile memory budget cannot admit one tile; increase --tile-memory-mib or use a larger rebuild cap after review"
    );
    Ok((workers, total))
}

/// A count every this many 64-bit words of the box's bits.
const RANK_WORDS: usize = 8;

/// Which junction numbers a box holds, and each one's row: a bit per junction
/// number over the box's span, from `start`, and the count of set bits before
/// every eighth word. Two memory reads and a popcount, no search.
pub struct Index {
    start: u32,
    bits: &'static [u64],
    ranks: &'static [u32],
}

impl Index {
    fn words(members: &[u32]) -> usize {
        match (members.first(), members.last()) {
            (Some(&a), Some(&b)) => ((b - a) as usize + 1).div_ceil(64),
            _ => 0,
        }
    }

    /// The bits and ranks for sorted, distinct members.
    pub fn build(members: &[u32]) -> (Vec<u64>, Vec<u32>) {
        let start = members.first().copied().unwrap_or(0);
        let mut bits = vec![0u64; Self::words(members)];
        for &v in members {
            let i = (v - start) as usize;
            bits[i / 64] |= 1 << (i % 64);
        }
        let mut ranks = Vec::with_capacity(bits.len().div_ceil(RANK_WORDS));
        let mut total = 0u32;
        for chunk in bits.chunks(RANK_WORDS) {
            ranks.push(total);
            total += chunk.iter().map(|w| w.count_ones()).sum::<u32>();
        }
        (bits, ranks)
    }

    pub fn new(start: u32, bits: &'static [u64], ranks: &'static [u32]) -> Index {
        Index { start, bits, ranks }
    }

    /// The junction's row, or None outside the box.
    #[inline]
    pub fn row(&self, v: u32) -> Option<usize> {
        let i = v.checked_sub(self.start)? as usize;
        let word = i / 64;
        let w = *self.bits.get(word)?;
        let bit = 1u64 << (i % 64);
        if w & bit == 0 {
            return None;
        }
        let block = word / RANK_WORDS;
        let before: u32 = self.bits[block * RANK_WORDS..word].iter().map(|w| w.count_ones()).sum();
        Some((self.ranks[block] + before + (w & (bit - 1)).count_ones()) as usize)
    }
}

/// One tile's landmarks for one model.
pub struct Table {
    pub key: Key,
    pub nodes: Vec<u32>,
    count: usize,
    /// What a stored unit is worth.
    scale: f32,
    index: Index,
    /// Per row: the minimum over arriving states for each landmark, then the maximum.
    rows: &'static [u16],
}

/// One query's fixed destination rows, with one source-row lookup per bound.
/// Keep each endpoint's maximum separate, then take their minimum, exactly
/// as two calls to Table::bound do (interchanging min and max is weaker).
pub(crate) struct PreparedBound<'a> {
    table: &'a Table,
    highs: Vec<(usize, f32, f32)>,
}
impl PreparedBound<'_> {
    #[inline]
    pub(crate) fn bound(&self, v: u32) -> f32 {
        let Some(rv) = self.table.row(v) else { return 0.0 };
        let row = rv * 2 * self.table.count;
        let (mut first, mut second) = (0.0f32, 0.0f32);
        for &(l, a, b) in &self.highs {
            let low = f32::from(self.table.rows[row + l]);
            first = first.max(((low - a - 1.0) * self.table.scale).max(0.0));
            second = second.max(((low - b - 1.0) * self.table.scale).max(0.0));
        }
        first.min(second)
    }
}
impl Table {
    pub fn new(key: Key, nodes: Vec<u32>, scale: f32, index: Index, rows: &'static [u16]) -> Table {
        let count = nodes.len();
        Table {
            key,
            nodes,
            count,
            scale,
            index,
            rows,
        }
    }

    pub fn row(&self, v: u32) -> Option<usize> {
        self.index.row(v)
    }

    /// A lower bound on the cost from v (row `rv`) to t (row `rt`) by landmark l.
    #[inline]
    fn bound_rows(&self, l: usize, rv: usize, rt: usize) -> f32 {
        let low = self.rows[rv * 2 * self.count + l];
        let high = self.rows[rt * 2 * self.count + self.count + l];
        ((f32::from(low) - f32::from(high) - 1.0) * self.scale).max(0.0)
    }

    /// The landmarks that bound the cost from `s` to `t` best.
    pub fn active(&self, s: u32, t: u32) -> Vec<usize> {
        let (Some(rs), Some(rt)) = (self.row(s), self.row(t)) else {
            return Vec::new();
        };
        let mut ls: Vec<(f32, usize)> = (0..self.count).map(|l| (self.bound_rows(l, rs, rt), l)).collect();
        ls.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        ls.into_iter().take(ACTIVE).map(|x| x.1).collect()
    }

    /// A lower bound on the cost from v to t by the given landmarks; nothing
    /// for a junction outside the box.
    #[inline]
    pub fn bound(&self, v: u32, t: u32, active: &[usize]) -> f32 {
        let (Some(rv), Some(rt)) = (self.row(v), self.row(t)) else { return 0.0 };
        active.iter().fold(0.0f32, |b, &l| b.max(self.bound_rows(l, rv, rt)))
    }

    pub(crate) fn prepare_bound(&self, a: u32, b: u32, active: &[usize]) -> PreparedBound<'_> {
        let highs = match (self.row(a), self.row(b)) {
            (Some(ra), Some(rb)) => active
                .iter()
                .map(|&l| {
                    (
                        l,
                        f32::from(self.rows[ra * 2 * self.count + self.count + l]),
                        f32::from(self.rows[rb * 2 * self.count + self.count + l]),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        PreparedBound { table: self, highs }
    }
    pub fn bytes(&self) -> usize {
        self.rows.len() * 2 + self.index.bits.len() * 8 + self.index.ranks.len() * 4
    }

    /// The mapped membership bits, ranks and costs, for page-cache warming.
    pub fn mapped_sections(&self) -> [&'static [u8]; 3] {
        [
            bytemuck::cast_slice(self.index.bits),
            bytemuck::cast_slice(self.index.ranks),
            bytemuck::cast_slice(self.rows),
        ]
    }
}

/// What a catalog has to match: the model's weights and turn costs (turn-aware
/// tables include them), without a rider's settings, which only divide the
/// bound, or the search's own settings.
fn tile_weights(p: &Params) -> Params {
    Params {
        car_motorway_extra: 0.0,
        car_trunk_extra: 0.0,
        car_turn_extra: 0.0,
        car_turn_per_km: 0.0,
        car_turn_max: 0.0,
        car_bend_extra: 0.0,
        alley_factor: 1.0,
        long_leg_m: 25_000.0,
        long_leg_weight: 1.0,
        tile_leg_weight: 1.0,
        detour_cap: 0.0,
        detour_extra_m: 0.0,
        ..crate::cost::profile_only(p)
    }
}

/// The model's catalog, and what to divide its bound by for a rider's
/// settings: worked out under exactly its weights and turn costs, or else
/// under ones cheaper by lower turn costs, lower distance influence or higher moderate
/// and busy-grade factors, as `landmarks::pick` allows continental sets. That catalog still bounds
/// the dearer model, looser: the detour cap's retries raise distance
/// influence, and keep their tiles that way (#49). Any other near match is no
/// match: a catalog with a dearer turn could overestimate.
pub fn pick(catalogs: &[std::sync::Arc<Catalog>], p: &Params) -> Option<(std::sync::Arc<Catalog>, f32)> {
    // Old walking turns can cost more than a same-corner sided move.
    // The tile builder still uses direction states; refuse sided tiles too.
    if p.foot && p.sides {
        return None;
    }
    let want = tile_weights(p);
    let exact = serde_json::to_value(&want).ok();
    catalogs
        .iter()
        .find(|c| serde_json::to_value(tile_weights(&c.params)).ok() == exact)
        .or_else(|| {
            catalogs.iter().find(|c| {
                let mut relaxed = want.clone();
                if relaxed.distance_influence >= c.params.distance_influence {
                    relaxed.distance_influence = c.params.distance_influence;
                }
                if relaxed.busy_grade > 0.0 && relaxed.busy_grade <= c.params.busy_grade && c.params.busy_grade <= 1.0 {
                    relaxed.busy_grade = c.params.busy_grade;
                }
                if relaxed.moderate_factor >= 0.0 && relaxed.moderate_factor <= c.params.moderate_factor {
                    relaxed.moderate_factor = c.params.moderate_factor;
                }
                if relaxed.right >= c.params.right && c.params.right >= 0.0 {
                    relaxed.right = c.params.right;
                }
                if relaxed.left >= c.params.left && c.params.left >= 0.0 {
                    relaxed.left = c.params.left;
                }
                if relaxed.sharp_extra >= c.params.sharp_extra && c.params.sharp_extra >= 0.0 {
                    relaxed.sharp_extra = c.params.sharp_extra;
                }
                if relaxed.u_turn >= c.params.u_turn && c.params.u_turn >= 0.0 {
                    relaxed.u_turn = c.params.u_turn;
                }
                if relaxed.left_across_busy >= c.params.left_across_busy && c.params.left_across_busy >= 0.0 {
                    relaxed.left_across_busy = c.params.left_across_busy;
                }
                if relaxed.left_across_busy_light >= c.params.left_across_busy_light && c.params.left_across_busy_light >= 0.0 {
                    relaxed.left_across_busy_light = c.params.left_across_busy_light;
                }
                if relaxed.enter_busy >= c.params.enter_busy && c.params.enter_busy >= 0.0 {
                    relaxed.enter_busy = c.params.enter_busy;
                }
                if relaxed.cross_busy >= c.params.cross_busy && c.params.cross_busy >= 0.0 {
                    relaxed.cross_busy = c.params.cross_busy;
                }
                if relaxed.cross_busy_light >= c.params.cross_busy_light && c.params.cross_busy_light >= 0.0 {
                    relaxed.cross_busy_light = c.params.cross_busy_light;
                }
                if relaxed.cross_moderate >= c.params.cross_moderate && c.params.cross_moderate >= 0.0 {
                    relaxed.cross_moderate = c.params.cross_moderate;
                }
                if relaxed.through_busy >= c.params.through_busy && c.params.through_busy >= 0.0 {
                    relaxed.through_busy = c.params.through_busy;
                }
                if relaxed.through_busy_light >= c.params.through_busy_light && c.params.through_busy_light >= 0.0 {
                    relaxed.through_busy_light = c.params.through_busy_light;
                }
                serde_json::to_value(relaxed).ok() == serde_json::to_value(tile_weights(&c.params)).ok()
            })
        })
        .map(|c| (c.clone(), crate::cost::modifier_factor_max(p)))
}

/// One model's tiles over one graph.
pub struct Catalog {
    /// The model they were worked out under, without a rider's settings.
    pub params: Params,
    pub grid: Grid,
    tables: Vec<Table>,
    by_key: HashMap<Key, usize>,
}

impl Catalog {
    pub fn new(params: Params, grid: Grid, tables: Vec<Table>) -> Catalog {
        let by_key = tables.iter().enumerate().map(|(i, t)| (t.key, i)).collect();
        Catalog { params, grid, tables, by_key }
    }

    /// The table for a leg: its midpoint's tile, if the map has it.
    pub fn table_for(&self, a: [f64; 2], b: [f64; 2]) -> Option<&Table> {
        self.by_key.get(&self.grid.key_of_leg(a, b)).map(|&i| &self.tables[i])
    }

    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    pub fn bytes(&self) -> usize {
        self.tables.iter().map(Table::bytes).sum()
    }
}

/// Reachability without ferries, used only for placement. The stored potentials
/// still use the full routing graph, including ferries.
fn land_reach(g: &Graph, m: &Metric, start: u32, backward: bool) -> Vec<bool> {
    let mut seen = vec![false; g.n_nodes()];
    let mut stack = vec![start];
    seen[start as usize] = true;
    while let Some(v) = stack.pop() {
        for &out in g.out_arcs(v) {
            let arc = if backward { out ^ 1 } else { out };
            let u = g.head(out);
            if !seen[u as usize] && m.usable(arc) && !g.way_of(arc).has(crate::graph::W_FERRY) {
                seen[u as usize] = true;
                stack.push(u);
            }
        }
    }
    seen
}

/// Extra candidates near dense parts of the land network. Their potentials
/// are built, but only COUNT columns survive into the file.
const INTERIOR_CANDIDATES: usize = 2;
const DENSITY_CELL_M: f64 = 10_000.0;
const INTERIOR_SEPARATION_M: f64 = 20_000.0;
const COVERAGE_SAMPLES: usize = 512;

#[derive(Default)]
struct Candidates {
    nodes: Vec<u32>,
    /// These interior candidates survive selection even when a peripheral
    /// landmark bounds more sampled pairs. Near a city, the last few percent
    /// of the bound matter at weight 1.01 (#78).
    interior: Vec<usize>,
}

/// The densest 10 km cells of the ferry-free component, at least 20 km apart.
/// Each representative is the junction nearest its cell's mean. Counts are
/// of junctions, not population. Ordered cells and junction-ID ties make the
/// result independent of hash iteration and worker scheduling.
fn interior_candidates(g: &Graph, members: &[u32], reachable: impl Fn(u32) -> bool, off: impl Fn(u32) -> (f64, f64)) -> Vec<u32> {
    use std::collections::BTreeMap;
    let cell = |v| {
        let (x, y) = off(v);
        (
            (x * M_PER_DEG_LON / DENSITY_CELL_M).floor() as i32,
            (y * M_PER_DEG_LAT / DENSITY_CELL_M).floor() as i32,
        )
    };
    let mut cells: BTreeMap<Key, (usize, f64, f64)> = BTreeMap::new();
    for &v in members {
        if !reachable(v) {
            continue;
        }
        let (x, y) = off(v);
        let c = cells.entry(cell(v)).or_default();
        c.0 += 1;
        c.1 += x;
        c.2 += y;
    }
    let mut representatives: BTreeMap<Key, (f64, u32)> = BTreeMap::new();
    for &v in members {
        if !reachable(v) {
            continue;
        }
        let key = cell(v);
        let c = cells[&key];
        let (x, y) = off(v);
        let distance = (x - c.1 / c.0 as f64).hypot(y - c.2 / c.0 as f64);
        let entry = representatives.entry(key).or_insert((f64::INFINITY, u32::MAX));
        if distance < entry.0 || (distance == entry.0 && v < entry.1) {
            *entry = (distance, v);
        }
    }
    let mut ranked: Vec<_> = cells.into_iter().collect();
    ranked.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let mut centers = Vec::new();
    for (key, _) in ranked {
        let node = representatives[&key].1;
        if centers
            .iter()
            .any(|&v| crate::graph::haversine(g.coord(v), g.coord(node)) < INTERIOR_SEPARATION_M)
        {
            continue;
        }
        centers.push(node);
        if centers.len() == INTERIOR_CANDIDATES {
            break;
        }
    }
    centers
}

/// Sample twelve peripheral candidates from the existing sixteen-sector ring
/// on the middle's ferry-free two-way component (#13). Keep eight after
/// coverage selection: the wider pool tightens weak long-leg bounds without
/// storing more rows. Twelve retains the measured gains of all sixteen with
/// less temporary memory. Add two interior candidates: a ring alone can miss
/// a dense city's approaches even with sixteen landmarks (#78).
fn choose(g: &Graph, m: &Metric, members: &[u32], count: usize, serial_placement: bool) -> Candidates {
    if count == 0 {
        return Candidates::default();
    }
    let sectors = count.max(crate::landmarks::DEFAULT_COUNT);
    let Some(&first) = members.first() else { return Candidates::default() };
    let origin = g.coord(first)[0];
    let n = members.len() as f64;
    let (mut cx, mut cy) = (0.0f64, 0.0f64);
    for &v in members {
        let c = g.coord(v);
        (cx, cy) = (cx + crate::geo::unwrap_longitude(origin, c[0]), cy + c[1]);
    }
    (cx, cy) = (cx / n, cy / n);
    let k = cy.to_radians().cos();
    let off = |v: u32| {
        let c = g.coord(v);
        (crate::geo::longitude_delta(cx, c[0]) * k, c[1] - cy)
    };
    let mut near: Vec<u32> = members.iter().copied().filter(|&v| g.out_arcs(v).iter().any(|&a| m.usable(a))).collect();
    near.sort_by(|&a, &b| {
        let (da, db) = (off(a), off(b));
        da.0.hypot(da.1).total_cmp(&db.0.hypot(db.1)).then(a.cmp(&b))
    });
    let reach = |d: &[bool], e: &[bool], v: u32| d[v as usize] && e[v as usize];
    let Some((out, back)) = connected_middle(&near, |middle| {
        // Serialize only with --tile-memory-mib: a nested join can let a
        // waiting worker start another tile while retaining this tile's
        // buffers, defeating admission by active worker count. Unbudgeted
        // builds retain the existing placement parallelism.
        let (out, back) = if serial_placement {
            (land_reach(g, m, middle, false), land_reach(g, m, middle, true))
        } else {
            rayon::join(|| land_reach(g, m, middle, false), || land_reach(g, m, middle, true))
        };
        let reached = members.iter().filter(|&&v| reach(&out, &back, v)).count();
        ((out, back), reached)
    }) else {
        return Candidates::default();
    };
    let mut best = vec![(-1.0, u32::MAX); sectors];
    for &v in members {
        if !reach(&out, &back, v) {
            continue;
        }
        let (dx, dy) = off(v);
        let sector = (((dy.atan2(dx) + std::f64::consts::PI) / std::f64::consts::TAU * sectors as f64) as usize).min(sectors - 1);
        let r = dx.hypot(dy);
        if r > best[sector].0 {
            best[sector] = (r, v);
        }
    }
    let mut candidates = Candidates {
        nodes: spread(&best, count.max(12)),
        interior: Vec::new(),
    };
    for node in interior_candidates(g, members, |v| reach(&out, &back, v), off) {
        let index = match candidates.nodes.iter().position(|&v| v == node) {
            Some(i) => i,
            None => {
                candidates.nodes.push(node);
                candidates.nodes.len() - 1
            }
        };
        candidates.interior.push(index);
    }
    candidates
}

/// Keep the interior candidates, then greedily cover the bounds supplied by
/// the whole pool on ordered pairs of 512 evenly sampled box junctions. The
/// objective is each pair's fraction of its best candidate bound, so costly
/// remote pairs do not dominate. Pairs span 1 km to twice the tile margin:
/// local numerical noise is excluded, and selection concerns legs
/// no longer than twice the margin. Without such pairs, lower candidate IDs win.
fn select(g: &Graph, grid: Grid, members: &[u32], candidates: &Candidates, rows: &[u16], count: usize) -> Vec<usize> {
    let n = candidates.nodes.len();
    let sample: Vec<_> = (0..members.len().min(COVERAGE_SAMPLES))
        .map(|i| i * members.len() / members.len().min(COVERAGE_SAMPLES))
        .collect();
    let mut covered = Vec::new();
    let mut bounds = Vec::new();
    for &a in &sample {
        for &b in &sample {
            let distance = crate::graph::haversine(g.coord(members[a]), g.coord(members[b]));
            if distance < 1_000.0 || distance > 2.0 * grid.margin_m {
                continue;
            }
            // Same quantized min/max difference as Table::bound_rows. Scale
            // cancels when divided by the best candidate for this pair.
            let bound = |l| (i32::from(rows[a * 2 * n + l]) - i32::from(rows[b * 2 * n + n + l]) - 1).max(0) as f32;
            let best = (0..n).map(bound).fold(0.0f32, f32::max);
            if best <= 0.0 {
                continue;
            }
            covered.push(0.0f32);
            bounds.extend((0..n).map(|l| bound(l) / best));
        }
    }
    let mut selected: Vec<_> = candidates.interior.iter().copied().take(count).collect();
    for (i, best) in covered.iter_mut().enumerate() {
        *best = selected.iter().fold(0.0f32, |v, &l| v.max(bounds[i * n + l]));
    }
    while selected.len() < count {
        let mut gains = vec![0.0f64; n];
        for (pair, &best) in bounds.chunks_exact(n).zip(&covered) {
            for (gain, &bound) in gains.iter_mut().zip(pair) {
                *gain += f64::from((bound - best).max(0.0));
            }
        }
        let next = (0..n)
            .filter(|l| !selected.contains(l))
            .max_by(|&a, &b| gains[a].total_cmp(&gains[b]).then_with(|| b.cmp(&a)))
            .unwrap();
        selected.push(next);
        for (i, best) in covered.iter_mut().enumerate() {
            *best = best.max(bounds[i * n + next]);
        }
    }
    selected.sort_unstable();
    selected
}

/// A tile's landmarks and rows, for a model: (landmarks, scale, rows), the
/// rows in member order (members sorted and distinct), 2 × count values each.
/// `serial_placement` disables nested reachability joins for memory admission.
pub fn build_table(g: &Graph, m: &Metric, grid: Grid, members: &[u32], count: usize, serial_placement: bool) -> (Vec<u32>, f32, Vec<u16>) {
    let candidates = choose(g, m, members, count, serial_placement);
    let (scale, mut rows) = rows_for(g, m, grid.ceiling, members, &candidates.nodes);
    let n = candidates.nodes.len();
    if n <= count {
        return (candidates.nodes, scale, rows);
    }
    let selected = select(g, grid, members, &candidates, &rows, count);
    // Compact in place: no second box-sized allocation. Read the whole
    // selected row first, since a destination row can overlap its source.
    let mut row = vec![0u16; 2 * count];
    for r in 0..members.len() {
        for (i, &l) in selected.iter().enumerate() {
            row[i] = rows[r * 2 * n + l];
            row[count + i] = rows[r * 2 * n + n + l];
        }
        rows[r * 2 * count..(r + 1) * 2 * count].copy_from_slice(&row);
    }
    rows.truncate(members.len() * 2 * count);
    (selected.into_iter().map(|l| candidates.nodes[l]).collect(), scale, rows)
}

/// The rows for given landmarks: (scale, rows).
fn rows_for(g: &Graph, m: &Metric, ceiling: f32, members: &[u32], nodes: &[u32]) -> (f32, Vec<u16>) {
    assert!(ceiling.is_finite() && ceiling > 0.0);
    let count = nodes.len();
    let scale = ceiling / f32::from(FAR - 1);
    // The value of an unreached state and the Dijkstra's ceiling must be the
    // same number, after the division's rounding.
    let limit = f64::from(scale) * f64::from(FAR - 1);
    let mut rows = vec![FAR - 1; members.len() * 2 * count];
    for (l, &node) in nodes.iter().enumerate() {
        let potentials = if !m.p.foot && g.has_via_bans() {
            turn_potentials::<true>(g, m, node, limit)
        } else {
            turn_potentials::<false>(g, m, node, limit)
        };
        for (v, low, high) in potentials {
            let Ok(r) = members.binary_search(&v) else { continue };
            rows[r * 2 * count + l] = (low / f64::from(scale)).floor().min(f64::from(FAR - 1)) as u16;
            rows[r * 2 * count + count + l] = (high / f64::from(scale)).floor().min(f64::from(FAR - 1)) as u16;
        }
    }
    (scale, rows)
}

impl Table {
    /// A table in memory for given landmarks and members (sorted, distinct),
    /// for tests and experiments. Its storage is leaked.
    pub fn with_landmarks(g: &Graph, m: &Metric, ceiling: f32, nodes: Vec<u32>, members: &[u32]) -> Table {
        let (scale, rows) = rows_for(g, m, ceiling, members, &nodes);
        let (bits, ranks) = Index::build(members);
        let index = Index::new(
            members.first().copied().unwrap_or(0),
            Box::leak(bits.into_boxed_slice()),
            Box::leak(ranks.into_boxed_slice()),
        );
        let key = members.first().map_or((0, 0), |&v| ONE_TILE.key(g.coord(v)));
        Table::new(key, nodes, scale, index, Box::leak(rows.into_boxed_slice()))
    }
}

/// One tile the size of the globe: every leg on a small test graph that
/// keeps to one side of the equator and of the prime meridian falls in it.
const ONE_TILE: Grid = Grid {
    tile_m: 4.0e7,
    margin_m: 0.0,
    ceiling: CEILING,
};

impl Catalog {
    /// A catalog of one table made `with_landmarks`, for any leg on its graph.
    pub fn single(params: Params, table: Table) -> Catalog {
        Catalog::new(params, ONE_TILE, vec![table])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_admission_covers_largest_concurrent_tiles() {
        assert_eq!(admitted_workers(vec![], 5, 1).unwrap(), (1, 0));
        // Any schedule of two distinct tiles fits, independent of input order.
        assert_eq!(admitted_workers(vec![20, 60, 40], 5, 100).unwrap(), (2, 100));
        assert_eq!(admitted_workers(vec![20, 60, 40], 1, 100).unwrap(), (1, 60));
        assert_eq!(admitted_workers(vec![20, 60, 40], 0, 100).unwrap(), (1, 60));
        assert!(admitted_workers(vec![60], 5, 59).is_err());
        assert_eq!(admitted_workers(vec![u64::MAX, 1], 5, u64::MAX).unwrap(), (1, u64::MAX));
        assert_eq!(tile_workspace_bytes(10, 20, 3, 5), 1056 * 1024 * 1024 + 320 + 24 + 330 + 280);
    }

    #[test]
    fn prepared_bound_preserves_endpoint_maxima_and_quantization() {
        let members = [10, 11, 1025, 2049];
        let (bits, ranks) = Index::build(&members);
        let index = Index::new(10, Box::leak(bits.into_boxed_slice()), Box::leak(ranks.into_boxed_slice()));
        // Destination maxima come from different landmarks. Taking min before
        // max would incorrectly give zero rather than 99 for the first row.
        let rows = &[100, 100, 100, 100, 0, 100, 0, 100, 100, 0, 100, 0, 65535, 0, 65535, 65535];
        let mut t = Table::new((0, 0), vec![10, 11], 1.0, index, rows);
        assert_eq!(t.prepare_bound(11, 1025, &[0, 1]).bound(10), 99.0);
        for scale in [1.0, 0.001, 37.125] {
            t.scale = scale;
            for active in [vec![], vec![0], vec![1], vec![0, 1], vec![1, 0]] {
                for a in [9, 10, 11, 1025, 2049, 2050] {
                    for b in [9, 10, 11, 1025, 2049, 2050] {
                        let prepared = t.prepare_bound(a, b, &active);
                        for v in [9, 10, 11, 512, 1025, 2049, 2050] {
                            assert_eq!(prepared.bound(v).to_bits(), t.bound(v, a, &active).min(t.bound(v, b, &active)).to_bits());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn leg_midpoint_uses_the_tile_at_the_seam() {
        let grid = Grid::default();
        for (a, b, mid) in [(179.9, -179.9, 180.0), (-179.9, 179.9, 180.0), (179.9, -179.8, -179.95)] {
            let (a, b) = ([a, 38.0], [b, 38.0]);
            assert_eq!(grid.key_of_leg(a, b), grid.key([mid, 38.0]));
            assert_eq!(grid.key_of_leg(a, b), grid.key_of_leg(b, a));
            assert_ne!(grid.key_of_leg(a, b), grid.key([0.0, 38.0]));
        }
    }

    /// Every member's row is its place in the members, across rank blocks,
    /// and every other junction number is outside the box.
    #[test]
    fn index_rows_are_member_order() {
        let mut members = Vec::new();
        let mut x = 7u32;
        let mut v = 1_000u32;
        for _ in 0..2_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            v += 1 + x % 9;
            members.push(v);
        }
        let (bits, ranks) = Index::build(&members);
        assert!(bits.len() > 4 * RANK_WORDS);
        let index = Index::new(members[0], Box::leak(bits.into_boxed_slice()), Box::leak(ranks.into_boxed_slice()));
        let mut next = 0;
        for v in 0..members.last().unwrap() + 200 {
            if members.get(next) == Some(&v) {
                assert_eq!(index.row(v), Some(next), "junction {v}");
                next += 1;
            } else {
                assert_eq!(index.row(v), None, "junction {v}");
            }
        }
        assert_eq!(Index::new(0, &[], &[]).row(0), None);
    }

    /// A point is in its own tile's box and in every box it's listed under,
    /// and a point within the margin of the tile above is in this tile's box.
    #[test]
    fn boxes_hold_their_tile_and_margin() {
        let grid = Grid::default();
        let mut holding = Vec::new();
        for lat in [-60.0, -33.9, 0.1, 38.6, 51.5, 64.1] {
            for lon in [-179.9, -122.4, -90.2, 0.0, 2.35, 139.7] {
                let p = [lon, lat];
                grid.boxes_holding(p, &mut holding);
                assert!(holding.contains(&grid.key(p)), "{p:?}");
                for &k in &holding {
                    let [w, s, e, n] = grid.bbox(k);
                    assert!(p[0] >= w && p[0] < e && p[1] >= s && p[1] < n, "{p:?} in {k:?}");
                }
                let (_, row) = grid.key(p);
                let north = [lon, (f64::from(row + 1) * grid.tile_m + grid.margin_m / 10.0) / M_PER_DEG_LAT];
                grid.boxes_holding(north, &mut holding);
                assert!(holding.iter().any(|&(_, r)| r == row), "{north:?} is near row {row}");
            }
        }
    }
}
