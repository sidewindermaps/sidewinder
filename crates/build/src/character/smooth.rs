//! Per-subsegment archetype capping, bounded 1D network smoothing on virtual
//! ~50 m sub-segments, sidewalk propagation, and global + 3 km local standout
//! curve calibration.

use super::snap::{BarrierIndex, StreetNameTable, is_alley_or_service, is_character_edge, tangent_angle_deg};
use super::{BuiltEdgePulse, ChannelSpec, Tier};
use rayon::prelude::*;
use sidewinder_core::cost;
use sidewinder_core::geo::{haversine, interpolate, longitude_delta, to_deg};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::snap::Snapper;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

/// 1D network smoothing radius, metres.
pub const SMOOTH_RADIUS_M: f64 = 120.0;
/// Target maximum length of a virtual sub-segment for 1D density normalization, metres.
pub const VIRTUAL_SEG_M: f32 = 50.0;
/// Safety ceiling on virtual sub-segments per single edge (covers >50 km single edges).
const MAX_SUB_SEGS: usize = 1024;
/// Minimum kernel weight required for a neighbor's archetypes to count toward diversity gates.
const ARCHETYPE_MIN_KERNEL: f64 = 0.25;
/// Neighborhood chain cap multiplier (`SMOOTH_RADIUS_M / VIRTUAL_SEG_M = 2.4` effective segments).
const NEIGHBORHOOD_CHAIN_SEGS: f64 = 2.4;
/// Distance cost multiplier when continuing along the same normalized street name.
pub const SAME_STREET_MULT: f64 = 1.0;
/// Distance cost multiplier when turning onto a cross-street, plaza, or unnamed way.
pub const CROSS_STREET_MULT: f64 = 1.6;
/// Maximum geometric distance from a sidewalk midpoint to its scored street, metres.
pub const SIDEWALK_BESIDE_M: f64 = 18.0;
/// Maximum distance when `PathName::beside` matches the street name, metres.
pub const SIDEWALK_NAMED_M: f64 = 25.0;
/// Maximum undirected bearing difference between sidewalk and scored street, degrees.
pub const SIDEWALK_ANGLE_DEG: f64 = 25.0;

// Pulse two-stage log intensity curve parameters.
pub const INTENSITY_ZERO: f64 = 0.5;
pub const INTENSITY_BASE: f64 = 4.0;
pub const INTENSITY_KNEE: f64 = 0.75;
pub const INTENSITY_FULL: f64 = 32.0;
pub const INTENSITY_STEPS: u8 = 16;

// 3 km local standout curve parameters.
pub const LOCAL_RADIUS_M: f64 = 3000.0;
pub const LOCAL_FLOOR: f64 = 2.0;
pub const LOCAL_FULL: f64 = 2.5;
pub const LOCAL_STEPS: u8 = 8;
pub const LOCAL_CELL_LNG: f64 = 0.00625;
pub const LOCAL_CELL_LAT: f64 = 0.005;
const LOCAL_LNG_PERIOD: i64 = (360.0 / LOCAL_CELL_LNG) as i64;
const METRES_PER_DEG: f64 = 6_371_008.8 * std::f64::consts::PI / 180.0;

/// Minimum `r = raw / min_threshold` for small-town routing-only rescue when `local_step >= 2`.
const SMALL_TOWN_RESCUE_MIN_R: f64 = 0.40;
/// Number of parallel chunks per deterministic sequential merge wave (caps transient RAM).
const WAVE_CHUNKS: usize = 32;

/// Number of equal-length virtual sub-segments (each `<= 50 m`) for an edge of length `len_m`.
#[inline]
pub(crate) fn num_subsegments(len_m: f32) -> usize {
    if !len_m.is_finite() || len_m <= VIRTUAL_SEG_M {
        1
    } else {
        ((len_m / VIRTUAL_SEG_M).ceil() as usize).clamp(1, MAX_SUB_SEGS)
    }
}

/// Global intensity in `[0.0, 1.0]` before rounding to sixteenths, from `r = count / min`.
pub fn intensity_of_ratio(r: f64) -> f64 {
    if r.is_nan() || r <= 0.0 {
        return 0.0;
    }
    let x = |v: f64| ((1.0 + v) / (1.0 + INTENSITY_ZERO)).ln() / ((1.0 + INTENSITY_BASE) / (1.0 + INTENSITY_ZERO)).ln();
    let v = x(r);
    let v = if v <= INTENSITY_KNEE {
        v
    } else {
        INTENSITY_KNEE + (1.0 - INTENSITY_KNEE) * (v - INTENSITY_KNEE) / (x(INTENSITY_FULL) - INTENSITY_KNEE)
    };
    v.clamp(0.0, 1.0)
}

/// Global intensity step (`0..=16`) from smoothed `count` and threshold `min`.
pub fn intensity_step(count: f64, min: f64) -> u8 {
    if count.is_nan() || count <= 0.0 || min.is_nan() || min <= 0.0 {
        return 0;
    }
    (intensity_of_ratio(count / min) * f64::from(INTENSITY_STEPS))
        .round()
        .clamp(0.0, f64::from(INTENSITY_STEPS)) as u8
}

/// 3 km local standout ratio in `[0.0, 1.0]` before rounding to eighths.
pub fn local_of(r: f64, mean: f64) -> f64 {
    if r.is_nan() || r <= 0.0 {
        return 0.0;
    }
    (((r + LOCAL_FLOOR) / (mean.max(0.0) + LOCAL_FLOOR)).ln() / LOCAL_FULL.ln()).clamp(0.0, 1.0)
}

/// 3 km local standout step (`0..=8`) from `r` and the 3 km length-weighted local mean.
pub fn local_step(r: f64, mean: f64) -> u8 {
    (local_of(r, mean) * f64::from(LOCAL_STEPS)).round().clamp(0.0, f64::from(LOCAL_STEPS)) as u8
}

/// Blended 4-bit routing nibble (`0..=15`) combining global `intensity_step`
/// (65% weight) and 3 km `local_step` (35% weight).
pub fn blend_routing_nibble(intensity_step: u8, local_step: u8) -> u8 {
    let norm = (0.65 * (f64::from(intensity_step) / f64::from(INTENSITY_STEPS)) + 0.35 * (f64::from(local_step) / f64::from(LOCAL_STEPS))).clamp(0.0, 1.0);
    (15.0 * norm).round().clamp(0.0, 15.0) as u8
}

/// One snapped POI contribution targeting a specific `(edge, frac, channel)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SnappedContrib {
    pub edge: u32,
    pub frac: f32,
    pub channel: u8,
    pub archetype: u8,
    pub tier: Tier,
    pub chain: bool,
    pub weight: f32,
    pub cap: f32,
    pub tod_weights: [f32; 4],
    pub urban_tod: bool,
}

#[derive(Clone, Copy, Default, Debug)]
struct SubSeed {
    non_chain: f32,
    chain: f32,
    hallmark: f32,
    strong_plus: f32,
    archetype_mask: u64,
    tod_sum: [f32; 4],
    tod_w: f32,
}

#[derive(Clone, Copy, Default, Debug)]
struct SmoothAcc {
    non_chain: f64,
    chain: f64,
    hallmark: f64,
    strong_plus: f64,
    archetype_mask: u64,
    tod_sum: [f64; 4],
    tod_w: f64,
}

impl SmoothAcc {
    #[inline]
    fn add(&mut self, seed: SubSeed, k: f64) {
        self.non_chain += k * f64::from(seed.non_chain);
        self.chain += k * f64::from(seed.chain);
        self.hallmark += k * f64::from(seed.hallmark);
        self.strong_plus += k * f64::from(seed.strong_plus);
        if k >= ARCHETYPE_MIN_KERNEL {
            self.archetype_mask |= seed.archetype_mask;
        }
        if seed.tod_w > 0.0 {
            for p in 0..4 {
                self.tod_sum[p] += k * f64::from(seed.tod_sum[p]);
            }
            self.tod_w += k * f64::from(seed.tod_w);
        }
    }

    #[inline]
    fn merge(&mut self, other: Self) {
        self.non_chain += other.non_chain;
        self.chain += other.chain;
        self.hallmark += other.hallmark;
        self.strong_plus += other.strong_plus;
        self.archetype_mask |= other.archetype_mask;
        for p in 0..4 {
            self.tod_sum[p] += other.tod_sum[p];
        }
        self.tod_w += other.tod_w;
    }
}

/// Output of scoring one channel:
/// - `pulse`: edges with `intensity_step > 0` for `pulse.pmtiles`
/// - `routing`: `(edge, routing_nibble)` for `SWCHAR01` (includes small-town local rescues)
#[derive(Clone, Debug, Default)]
pub(crate) struct ScoredChannel {
    pub pulse: Vec<BuiltEdgePulse>,
    pub routing: Vec<(u32, u8)>,
}

fn tier_rank(t: Tier) -> u8 {
    match t {
        Tier::Hallmark => 0,
        Tier::Strong => 1,
        Tier::Supporting => 2,
    }
}

type SubKey = (u32, u16);
type SubSeedEntry = (SubKey, Vec<(u8, SubSeed)>);
type EdgeScorePair = (Option<BuiltEdgePulse>, Option<(u32, u8)>);

/// Accumulates snapped contributions per virtual ~50 m sub-segment `(edge, sub)`
/// and channel, preventing both long-edge aggregation inflation and short-split
/// cap inflation.
fn build_sub_seeds(g: &Graph, specs: &[ChannelSpec], contribs: Vec<SnappedContrib>) -> Vec<SubSeedEntry> {
    if contribs.is_empty() {
        return Vec::new();
    }
    let mut keyed: Vec<(SubKey, SnappedContrib)> = contribs
        .into_par_iter()
        .map(|c| {
            let n_sub = num_subsegments(g.edge_len(c.edge as usize));
            let frac = if c.frac.is_finite() { c.frac.clamp(0.0, 1.0) } else { 0.5 };
            let sub = ((frac * n_sub as f32).floor() as usize).min(n_sub - 1) as u16;
            ((c.edge, sub), c)
        })
        .collect();

    // Sort deterministically: non-chains first, highest tier first, highest weight, highest cap.
    keyed.par_sort_unstable_by(|(ka, a), (kb, b)| {
        ka.cmp(kb)
            .then_with(|| a.channel.cmp(&b.channel))
            .then_with(|| a.chain.cmp(&b.chain))
            .then_with(|| tier_rank(a.tier).cmp(&tier_rank(b.tier)))
            .then_with(|| a.archetype.cmp(&b.archetype))
            .then_with(|| b.weight.total_cmp(&a.weight))
            .then_with(|| b.cap.total_cmp(&a.cap))
    });

    let mut out: Vec<(SubKey, Vec<(u8, SubSeed)>)> = Vec::new();
    let mut i = 0;
    while i < keyed.len() {
        let key = keyed[i].0;
        let len_m = g.edge_len(key.0 as usize).max(1.0);
        let n_sub = num_subsegments(len_m);
        let sub_len = len_m / n_sub as f32;
        let sub_frac = (sub_len / VIRTUAL_SEG_M).min(1.0);

        let mut sub_channels: Vec<(u8, SubSeed)> = Vec::new();
        while i < keyed.len() && keyed[i].0 == key {
            let ch = keyed[i].1.channel;
            let spec = &specs[ch as usize];
            let base_max_chain = spec.gate.max_chain_per_segment;
            let mut chain_used = 0.0f32;
            let mut arch_used: Vec<(u8, f32)> = Vec::new();
            let mut seed = SubSeed::default();

            while i < keyed.len() && keyed[i].0 == key && keyed[i].1.channel == ch {
                let c = keyed[i].1;
                i += 1;
                if !c.weight.is_finite() || c.weight <= 0.0 {
                    continue;
                }
                let mut w = c.weight;
                if c.chain {
                    if base_max_chain <= 0.0 {
                        continue;
                    }
                    let chain_limit = if base_max_chain.is_finite() {
                        (base_max_chain * sub_frac).max(w.min(base_max_chain))
                    } else {
                        f32::INFINITY
                    };
                    let rem = (chain_limit - chain_used).max(0.0);
                    w = w.min(rem);
                    if w <= 0.0 {
                        continue;
                    }
                }
                let eff_cap = if c.cap.is_finite() {
                    let cap = c.cap.max(0.0);
                    (cap * sub_frac).max(c.weight.min(cap))
                } else {
                    f32::INFINITY
                };
                let used_slot = match arch_used.iter_mut().find(|(a, _)| *a == c.archetype) {
                    Some(slot) => slot,
                    None => {
                        arch_used.push((c.archetype, 0.0));
                        arch_used.last_mut().unwrap()
                    }
                };
                let arch_rem = (eff_cap - used_slot.1).max(0.0);
                let add = w.min(arch_rem);
                if add <= 0.0 {
                    continue;
                }
                used_slot.1 += add;
                if c.chain {
                    chain_used += add;
                    seed.chain += add;
                } else {
                    seed.non_chain += add;
                    if c.archetype < 64 {
                        seed.archetype_mask |= 1u64 << c.archetype;
                    }
                }
                match c.tier {
                    Tier::Hallmark => {
                        seed.hallmark += add;
                        seed.strong_plus += add;
                    }
                    Tier::Strong => {
                        seed.strong_plus += add;
                    }
                    Tier::Supporting => {}
                }
                if c.urban_tod {
                    for p in 0..4 {
                        seed.tod_sum[p] += add * c.tod_weights[p];
                    }
                    seed.tod_w += add;
                }
            }
            if seed.non_chain + seed.chain > 0.0 {
                sub_channels.push((ch, seed));
            }
        }
        if !sub_channels.is_empty() {
            out.push((key, sub_channels));
        }
    }
    out
}

#[derive(Clone, Copy)]
struct HeapItem {
    dist: f64,
    node: u32,
    in_alley: bool,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.dist.total_cmp(&other.dist) == Ordering::Equal && self.node == other.node && self.in_alley == other.in_alley
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.node.cmp(&self.node))
            .then_with(|| other.in_alley.cmp(&self.in_alley))
    }
}

#[derive(Default)]
struct DijkstraScratch {
    heap: BinaryHeap<HeapItem>,
    node_dist: HashMap<(u32, bool), f64>,
    sub_dist: HashMap<SubKey, f64>,
}

type EdgeTodAcc = HashMap<u32, ([f64; 4], f64)>;

/// Runs bounded `SMOOTH_RADIUS_M` 1D network Dijkstra across virtual ~50 m
/// sub-segments, applies triangular kernel `k(d) = 1 - d / D`, enforces
/// per-channel hallmark/diversity/chain gates per sub-segment, and aggregates
/// back to parent edges by length-weighted mean (plus urban time-of-day activity).
fn smooth_network(g: &Graph, names: &StreetNameTable, specs: &[ChannelSpec], seeds: &[SubSeedEntry]) -> (Vec<HashMap<u32, f64>>, EdgeTodAcc) {
    let n_ch = specs.len();
    if seeds.is_empty() || n_ch == 0 {
        return (vec![HashMap::new(); n_ch], HashMap::new());
    }

    // Wave-based fixed-size parallel chunks merged sequentially in deterministic order.
    const CHUNK: usize = 2048;
    let seed_chunks: Vec<&[SubSeedEntry]> = seeds.chunks(CHUNK).collect();
    let mut merged: Vec<HashMap<SubKey, SmoothAcc>> = (0..n_ch).map(|_| HashMap::new()).collect();

    for wave in seed_chunks.chunks(WAVE_CHUNKS) {
        let wave_maps: Vec<Vec<HashMap<SubKey, SmoothAcc>>> = wave
            .par_iter()
            .map(|chunk| {
                let mut local: Vec<HashMap<SubKey, SmoothAcc>> = (0..n_ch).map(|_| HashMap::new()).collect();
                let mut scratch = DijkstraScratch::default();

                for &((s, s_sub), ref ch_seeds) in *chunk {
                    let he_s = g.hot_edge(s as usize);
                    let source_wi = g.way_hot(he_s.way);
                    let source_is_alley = is_alley_or_service(source_wi);
                    let source_norm = names.edge_norm_id(g, s as usize);
                    let source_way = he_s.way;
                    let len_s = f64::from(he_s.len.max(0.0));
                    let n_sub_s = num_subsegments(he_s.len);
                    let sub_len_s = len_s / n_sub_s as f64;
                    let s_sub_usize = (s_sub as usize).min(n_sub_s - 1);

                    scratch.heap.clear();
                    scratch.node_dist.clear();
                    scratch.sub_dist.clear();

                    // Internal sub-segments on the same edge `s`.
                    for j in 0..n_sub_s {
                        let d_int = (j.abs_diff(s_sub_usize) as f64) * sub_len_s;
                        if d_int < SMOOTH_RADIUS_M {
                            scratch.sub_dist.insert((s, j as u16), d_int);
                        }
                    }

                    // Push both endpoints of `s` at center-to-endpoint distances.
                    let d_from = (s_sub_usize as f64 + 0.5) * sub_len_s;
                    let d_to = ((n_sub_s - 1 - s_sub_usize) as f64 + 0.5) * sub_len_s;
                    for (node, d0) in [(he_s.from, d_from), (he_s.to, d_to)] {
                        if d0 < SMOOTH_RADIUS_M {
                            let prev = scratch.node_dist.get(&(node, source_is_alley)).copied().unwrap_or(f64::INFINITY);
                            if d0 < prev {
                                scratch.node_dist.insert((node, source_is_alley), d0);
                                scratch.heap.push(HeapItem {
                                    dist: d0,
                                    node,
                                    in_alley: source_is_alley,
                                });
                            }
                        }
                    }

                    while let Some(HeapItem { dist: d_u, node: u, in_alley }) = scratch.heap.pop() {
                        if d_u > scratch.node_dist.get(&(u, in_alley)).copied().unwrap_or(f64::INFINITY) {
                            continue;
                        }
                        for &de in g.out_arcs(u) {
                            let e = de >> 1;
                            if e == s || !is_character_edge(g, e as usize) {
                                continue;
                            }
                            let he_e = g.hot_edge(e as usize);
                            let wi_e = g.way_hot(he_e.way);
                            let edge_is_alley = is_alley_or_service(wi_e);
                            if edge_is_alley && !in_alley {
                                continue;
                            }
                            let same_street = (source_norm != 0 && names.edge_norm_id(g, e as usize) == source_norm) || he_e.way == source_way;
                            let mult = if same_street { SAME_STREET_MULT } else { CROSS_STREET_MULT };
                            let n_sub_e = num_subsegments(he_e.len);
                            let w_sub = (f64::from(he_e.len.max(0.0)) / n_sub_e as f64) * mult;
                            let from_start = de & 1 == 0;
                            for step in 0..n_sub_e {
                                let d_sub = d_u + (step as f64 + 0.5) * w_sub;
                                if d_sub >= SMOOTH_RADIUS_M {
                                    break;
                                }
                                let sub_idx = if from_start { step } else { n_sub_e - 1 - step } as u16;
                                scratch
                                    .sub_dist
                                    .entry((e, sub_idx))
                                    .and_modify(|cur| {
                                        if d_sub < *cur {
                                            *cur = d_sub;
                                        }
                                    })
                                    .or_insert(d_sub);
                            }
                            let d_v = d_u + n_sub_e as f64 * w_sub;
                            if d_v < SMOOTH_RADIUS_M {
                                let v = g.head(de);
                                let next_in_alley = in_alley && edge_is_alley;
                                let prev = scratch.node_dist.get(&(v, next_in_alley)).copied().unwrap_or(f64::INFINITY);
                                if d_v < prev {
                                    scratch.node_dist.insert((v, next_in_alley), d_v);
                                    scratch.heap.push(HeapItem {
                                        dist: d_v,
                                        node: v,
                                        in_alley: next_in_alley,
                                    });
                                }
                            }
                        }
                    }

                    let mut reached: Vec<(SubKey, f64)> = scratch.sub_dist.iter().map(|(&k, &d)| (k, d)).collect();
                    reached.sort_unstable_by_key(|&(k, _)| k);
                    for (sub_key, d) in reached {
                        let k = (1.0 - d / SMOOTH_RADIUS_M).max(0.0);
                        if k <= 0.0 {
                            continue;
                        }
                        for &(ch, seed) in ch_seeds {
                            local[ch as usize].entry(sub_key).or_default().add(seed, k);
                        }
                    }
                }
                local
            })
            .collect();

        for chunk_map in wave_maps {
            for (ch, map) in chunk_map.into_iter().enumerate() {
                let dst = &mut merged[ch];
                for (k, acc) in map {
                    dst.entry(k).or_default().merge(acc);
                }
            }
        }
    }

    // Apply per-channel gates per virtual sub-segment, then aggregate to parent edge
    // by length-weighted mean (every sub-segment of an edge has equal length).
    // Simultaneously accumulate urban time-of-day activity across gated urban channels.
    let mut edge_tod: HashMap<u32, ([f64; 4], f64)> = HashMap::new();
    let per_channel_raw: Vec<HashMap<u32, f64>> = merged
        .into_iter()
        .enumerate()
        .map(|(ch, map)| {
            let is_waterfront = specs[ch].builtin == Some(graph::CH_WATERFRONT as u8);
            let gate = specs[ch].gate;
            let max_nb_chain = if gate.max_chain_per_segment.is_finite() {
                f64::from(gate.max_chain_per_segment.max(0.0)) * NEIGHBORHOOD_CHAIN_SEGS
            } else {
                f64::INFINITY
            };
            let mut sub_entries: Vec<(SubKey, SmoothAcc)> = map.into_iter().collect();
            sub_entries.sort_unstable_by_key(|&(k, _)| k);

            let mut edge_sums: HashMap<u32, f64> = HashMap::new();
            for ((edge, _sub), acc) in sub_entries {
                let capped_chain = acc.chain.min(max_nb_chain);
                let total = acc.non_chain + capped_chain;
                if total > 0.0
                    && acc.hallmark >= gate.min_hallmark
                    && acc.strong_plus >= gate.min_strong_plus
                    && acc.archetype_mask.count_ones() >= gate.min_archetypes
                    && acc.non_chain >= gate.min_non_chain
                {
                    *edge_sums.entry(edge).or_default() += total;
                    if !is_waterfront && acc.tod_w > 0.0 {
                        let scale = total / acc.tod_w;
                        let entry = edge_tod.entry(edge).or_insert(([0.0; 4], 0.0));
                        for p in 0..4 {
                            entry.0[p] += acc.tod_sum[p] * scale;
                        }
                        entry.1 += total;
                    }
                }
            }
            for (&edge, sum) in &mut edge_sums {
                let n_sub = num_subsegments(g.edge_len(edge as usize)) as f64;
                *sum /= n_sub;
            }
            edge_sums
        })
        .collect();
    (per_channel_raw, edge_tod)
}

/// Computes the midpoint (`[lng, lat]` degrees) and unit local tangent vector
/// of edge `e`.
fn edge_midpoint_and_tangent(g: &Graph, e: usize) -> Option<([f64; 2], [f64; 2])> {
    let pts = g.edge_points(e);
    if pts.len() < 2 {
        return None;
    }
    let mut total = 0.0;
    for w in pts.windows(2) {
        total += haversine([to_deg(w[0][0]), to_deg(w[0][1])], [to_deg(w[1][0]), to_deg(w[1][1])]);
    }
    let half = total * 0.5;
    let mut acc = 0.0;
    let n_segs = pts.len() - 1;
    for (seg_idx, w) in pts.windows(2).enumerate() {
        let a = [to_deg(w[0][0]), to_deg(w[0][1])];
        let b = [to_deg(w[1][0]), to_deg(w[1][1])];
        let d = haversine(a, b);
        if acc + d >= half || seg_idx + 1 == n_segs {
            let f = if d > 0.0 { ((half - acc) / d).clamp(0.0, 1.0) } else { 0.5 };
            let mid = interpolate(a, b, f);
            let kx = mid[1].to_radians().cos().abs().max(1e-6) * 111_320.0;
            let ky = 110_540.0;
            let vx = longitude_delta(a[0], b[0]) * kx;
            let vy = (b[1] - a[1]) * ky;
            let len = vx.hypot(vy);
            let tan = if len > 1e-9 { [vx / len, vy / len] } else { [1.0, 0.0] };
            return Some((mid, tan));
        }
        acc += d;
    }
    None
}

/// Closest point and unit tangent on edge `e` to `origin`.
fn closest_on_edge(g: &Graph, e: u32, origin: [f64; 2]) -> Option<(f64, [f64; 2], [f64; 2])> {
    let pts = g.edge_points(e as usize);
    if pts.len() < 2 {
        return None;
    }
    let kx = origin[1].to_radians().cos().abs().max(1e-6) * 111_320.0;
    let ky = 110_540.0;
    let mut best_d2 = f64::INFINITY;
    let mut best_pt = [0.0, 0.0];
    let mut best_tan = [1.0, 0.0];
    for w in pts.windows(2) {
        let a = [to_deg(w[0][0]), to_deg(w[0][1])];
        let b = [to_deg(w[1][0]), to_deg(w[1][1])];
        let ax = longitude_delta(origin[0], a[0]) * kx;
        let ay = (a[1] - origin[1]) * ky;
        let bx = ax + longitude_delta(a[0], b[0]) * kx;
        let by = (b[1] - origin[1]) * ky;
        let (vx, vy) = (bx - ax, by - ay);
        let l2 = vx * vx + vy * vy;
        let t = if l2 > 0.0 { (-(ax * vx + ay * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
        let cx = ax + t * vx;
        let cy = ay + t * vy;
        let d2 = cx * cx + cy * cy;
        if d2 < best_d2 {
            best_d2 = d2;
            best_pt = interpolate(a, b, t);
            let len = l2.sqrt();
            if len > 1e-9 {
                best_tan = [vx / len, vy / len];
            }
        }
    }
    best_d2.is_finite().then(|| (best_d2.sqrt(), best_pt, best_tan))
}

/// Visits sample points along `pts` spaced by `step_m` metres (always including
/// start and end) without double-sampling interior vertices.
fn for_each_spaced_point(pts: &[[i32; 2]], step_m: f64, mut visit: impl FnMut([f64; 2])) {
    if pts.is_empty() {
        return;
    }
    let mut prev = [to_deg(pts[0][0]), to_deg(pts[0][1])];
    visit(prev);
    let mut next_at = step_m;
    let mut cum = 0.0f64;
    for &raw in &pts[1..] {
        let cur = [to_deg(raw[0]), to_deg(raw[1])];
        let seg = haversine(prev, cur);
        while seg > 0.0 && next_at <= cum + seg {
            let f = ((next_at - cum) / seg).clamp(0.0, 1.0);
            visit(interpolate(prev, cur, f));
            next_at += step_m;
        }
        cum += seg;
        prev = cur;
    }
    if pts.len() >= 2 && (cum - (next_at - step_m)).abs() > 1e-3 {
        visit(prev);
    }
}

/// Propagates scored street values (and urban time-of-day activity) onto adjacent
/// parallel `W2_SIDEWALK` or `PathName::beside` stretches running alongside the scored street.
fn propagate_to_sidewalks(
    g: &Graph,
    snapper: &Snapper,
    names: &StreetNameTable,
    barriers: &BarrierIndex,
    per_channel_raw: &mut [HashMap<u32, f64>],
    edge_tod: &mut HashMap<u32, ([f64; 4], f64)>,
) {
    let mut scored_edges: Vec<u32> = per_channel_raw.iter().flat_map(|m| m.keys().copied()).collect();
    if scored_edges.is_empty() {
        return;
    }
    scored_edges.par_sort_unstable();
    scored_edges.dedup();

    let pairs: Vec<(u32, u32)> = scored_edges
        .par_iter()
        .filter(|&&e| !g.way_hot_of(e * 2).has2(graph::W2_SIDEWALK | graph::W2_CROSSING))
        .flat_map_iter(|&e| {
            let pts = g.edge_points(e as usize);
            let e_norm = names.edge_norm_id(g, e as usize);
            let mut cands: Vec<u32> = Vec::new();
            for_each_spaced_point(pts, 25.0, |pt| {
                snapper.visit_edges_near(pt, SIDEWALK_NAMED_M, |sw| {
                    if sw != e {
                        cands.push(sw);
                    }
                });
            });
            cands.sort_unstable();
            cands.dedup();

            let mut matched = Vec::new();
            for sw in cands {
                if !is_character_edge(g, sw as usize) {
                    continue;
                }
                let wi_sw = g.way_hot_of(sw * 2);
                if wi_sw.has2(graph::W2_CROSSING) {
                    continue;
                }
                let pn = g.path_name(sw);
                let is_sidewalk = wi_sw.has2(graph::W2_SIDEWALK);
                let has_beside = pn.is_some_and(|p| p.beside != 0);
                if !is_sidewalk && !has_beside {
                    continue;
                }
                let Some((sw_mid, sw_tan)) = edge_midpoint_and_tangent(g, sw as usize) else {
                    continue;
                };
                let Some((dist, e_pt, e_tan)) = closest_on_edge(g, e, sw_mid) else {
                    continue;
                };
                if dist > SIDEWALK_NAMED_M || tangent_angle_deg(sw_tan, e_tan) > SIDEWALK_ANGLE_DEG {
                    continue;
                }
                let name_matched = pn.is_some_and(|p| p.beside != 0 && e_norm != 0 && names.str_norm_id(p.beside) == e_norm);
                let geom_matched = dist <= SIDEWALK_BESIDE_M;
                if !name_matched && !geom_matched {
                    continue;
                }
                if barriers.segment_crosses_barrier(sw_mid, e_pt) {
                    continue;
                }
                matched.push((sw, e));
            }
            matched
        })
        .collect();

    if pairs.is_empty() {
        return;
    }

    let mut updates: Vec<(usize, u32, f64)> = Vec::new();
    for (ch, map) in per_channel_raw.iter().enumerate() {
        if map.is_empty() {
            continue;
        }
        for &(sw, src) in &pairs {
            if let Some(&val) = map.get(&src) {
                updates.push((ch, sw, val));
            }
        }
    }
    for (ch, sw, val) in updates {
        per_channel_raw[ch]
            .entry(sw)
            .and_modify(|cur| {
                if val > *cur {
                    *cur = val;
                }
            })
            .or_insert(val);
    }

    // Propagate urban time-of-day activity from scored streets to their parallel sidewalks.
    if !edge_tod.is_empty() {
        let mut sw_tod_updates: HashMap<u32, ([f64; 4], f64)> = HashMap::new();
        for &(sw, src) in &pairs {
            if let Some(&(sums, w)) = edge_tod.get(&src)
                && w > 0.0
            {
                let entry = sw_tod_updates.entry(sw).or_insert(([0.0; 4], 0.0));
                for p in 0..4 {
                    entry.0[p] += sums[p];
                }
                entry.1 += w;
            }
        }
        for (sw, (sums, w)) in sw_tod_updates {
            edge_tod
                .entry(sw)
                .and_modify(|cur| {
                    for p in 0..4 {
                        cur.0[p] += sums[p];
                    }
                    cur.1 += w;
                })
                .or_insert((sums, w));
        }
    }
}

#[inline]
fn wrap_cell(x: i64, period: i64) -> i64 {
    (x + period / 2).rem_euclid(period) - period / 2
}

#[inline]
fn local_cell(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / LOCAL_CELL_LNG).floor() as i64, LOCAL_LNG_PERIOD),
        (p[1] / LOCAL_CELL_LAT).floor() as i64,
    )
}

#[inline]
fn local_corner(p: [f64; 2]) -> (i64, i64, f64, f64) {
    let (u, v) = (p[0] / LOCAL_CELL_LNG - 0.5, p[1] / LOCAL_CELL_LAT - 0.5);
    (u.floor() as i64, v.floor() as i64, u - u.floor(), v - v.floor())
}

/// Antimeridian-safe representative midpoint for stretch `e`.
#[inline]
pub(crate) fn edge_mid(g: &Graph, e: usize) -> [f64; 2] {
    let pts = g.street_points(e);
    if pts.is_empty() {
        return [0.0, 0.0];
    }
    let p = pts[pts.len() / 2];
    let q = pts[(pts.len() - 1) / 2];
    interpolate([to_deg(p[0]), to_deg(p[1])], [to_deg(q[0]), to_deg(q[1])], 0.5)
}

#[inline]
fn edge_usable_for_local_mean(g: &Graph, e: usize) -> bool {
    let de = (e * 2) as u32;
    let wi = g.way_hot_of(de);
    if wi.has(graph::W_FERRY) {
        return false;
    }
    cost::foot_usable(g, de) || cost::foot_usable(g, de + 1) || cost::bike_usable(g, de) || cost::bike_usable(g, de + 1)
}

/// Runs the full urban smoothing pipeline: virtual ~50 m sub-segment capping ->
/// 1D network smoothing -> channel gates -> edge mean aggregation -> sidewalk
/// propagation -> global `intensity_step` + 3 km `local_step` + blended `routing_nibble`,
/// returning per-channel outputs alongside normalized 4-bit `[morning, day, evening, late]`
/// time-of-day nibbles per urban edge.
pub(crate) fn smooth_and_score_channels(
    g: &Graph,
    snapper: &Snapper,
    names: StreetNameTable,
    barriers: &BarrierIndex,
    specs: &[ChannelSpec],
    contribs: Vec<SnappedContrib>,
) -> (Vec<ScoredChannel>, HashMap<u32, [u8; 4]>) {
    let n_ch = specs.len();
    let n_edges = g.n_edges();
    if n_ch == 0 || n_edges == 0 {
        return (vec![ScoredChannel::default(); n_ch], HashMap::new());
    }

    let seeds = build_sub_seeds(g, specs, contribs);
    let (mut per_channel_raw, mut edge_tod) = smooth_network(g, &names, specs, &seeds);
    drop(seeds);
    propagate_to_sidewalks(g, snapper, &names, barriers, &mut per_channel_raw, &mut edge_tod);
    drop(names);

    let any_local = specs.iter().enumerate().any(|(c, s)| s.use_local_blend && !per_channel_raw[c].is_empty());

    type CellSums = HashMap<(i64, i64), f64>;

    // Build 3 km local denominator (`cell_len`) and numerators (`cell_r[c]`) in deterministic waves.
    let (cell_len, cell_r) = if any_local {
        const CHUNK: usize = 65_536;
        let n_chunks = n_edges.div_ceil(CHUNK);
        let mut total_len: CellSums = HashMap::new();
        let mut total_r: Vec<CellSums> = (0..n_ch).map(|_| HashMap::new()).collect();

        for wave_start in (0..n_chunks).step_by(WAVE_CHUNKS) {
            let wave_end = (wave_start + WAVE_CHUNKS).min(n_chunks);
            let parts: Vec<(CellSums, Vec<CellSums>)> = (wave_start..wave_end)
                .into_par_iter()
                .map(|chunk_idx| {
                    let start = chunk_idx * CHUNK;
                    let end = (start + CHUNK).min(n_edges);
                    let mut len_map: CellSums = HashMap::new();
                    let mut r_maps: Vec<CellSums> = (0..n_ch).map(|_| HashMap::new()).collect();
                    for e in start..end {
                        if !edge_usable_for_local_mean(g, e) {
                            continue;
                        }
                        let len = f64::from(g.edge_len(e));
                        if len <= 0.0 {
                            continue;
                        }
                        let lc = local_cell(edge_mid(g, e));
                        *len_map.entry(lc).or_default() += len;
                        let eu = e as u32;
                        for (c, spec) in specs.iter().enumerate() {
                            if !spec.use_local_blend || spec.gate.min_threshold <= 0.0 {
                                continue;
                            }
                            if let Some(&raw) = per_channel_raw[c].get(&eu)
                                && raw > 0.0
                            {
                                *r_maps[c].entry(lc).or_default() += len * (raw / spec.gate.min_threshold);
                            }
                        }
                    }
                    (len_map, r_maps)
                })
                .collect();

            for (lmap, rmaps) in parts {
                for (k, v) in lmap {
                    *total_len.entry(k).or_default() += v;
                }
                for (c, rmap) in rmaps.into_iter().enumerate() {
                    for (k, v) in rmap {
                        *total_r[c].entry(k).or_default() += v;
                    }
                }
            }
        }
        (total_len, total_r)
    } else {
        (HashMap::new(), vec![HashMap::new(); n_ch])
    };

    // Score each channel into `pulse` (strictly `intensity_step > 0`) and `routing`
    // (`intensity_step > 0 || (r >= SMALL_TOWN_RESCUE_MIN_R && local_step >= 2)`),
    // freeing each channel's raw and local-numerator maps as soon as it finishes.
    let mut out = Vec::with_capacity(n_ch);
    for (spec, (raw_map, r_map)) in specs.iter().zip(per_channel_raw.into_iter().zip(cell_r)) {
        if raw_map.is_empty() || spec.gate.min_threshold <= 0.0 {
            out.push(ScoredChannel::default());
            continue;
        }
        let mut entries: Vec<(u32, f64)> = raw_map.into_iter().collect();
        entries.par_sort_unstable_by_key(|&(e, _)| e);

        let scored: Vec<EdgeScorePair> = if spec.use_local_blend {
            let mut need: Vec<(i64, i64)> = entries
                .par_iter()
                .flat_map_iter(|&(e, _)| {
                    let (i, j, _, _) = local_corner(edge_mid(g, e as usize));
                    [(i, j), (i + 1, j), (i, j + 1), (i + 1, j + 1)]
                        .into_iter()
                        .map(|(a, b)| (wrap_cell(a, LOCAL_LNG_PERIOD), b))
                })
                .collect();
            need.par_sort_unstable();
            need.dedup();

            let means: HashMap<(i64, i64), f64> = need
                .par_iter()
                .map(|&(i, j)| {
                    let lat = (j as f64 + 0.5) * LOCAL_CELL_LAT;
                    let rx = (LOCAL_RADIUS_M / (LOCAL_CELL_LNG * METRES_PER_DEG * lat.to_radians().cos().max(0.05))).round() as i64;
                    let ry = (LOCAL_RADIUS_M / (LOCAL_CELL_LAT * METRES_PER_DEG)).round() as i64;
                    let (mut l, mut s) = (0.0, 0.0);
                    for a in i - rx..=i + rx {
                        let wa = wrap_cell(a, LOCAL_LNG_PERIOD);
                        for b in j - ry..=j + ry {
                            if let Some(&cl) = cell_len.get(&(wa, b)) {
                                l += cl;
                                if let Some(&cr) = r_map.get(&(wa, b)) {
                                    s += cr;
                                }
                            }
                        }
                    }
                    ((i, j), if l > 0.0 { s / l } else { 0.0 })
                })
                .collect();
            drop(r_map);

            entries
                .par_iter()
                .map(|&(e, raw)| {
                    let istep = intensity_step(raw, spec.gate.min_threshold);
                    let r = raw / spec.gate.min_threshold;
                    let (i, j, fx, fy) = local_corner(edge_mid(g, e as usize));
                    let at = |a: i64, b: i64| means.get(&(wrap_cell(a, LOCAL_LNG_PERIOD), b)).copied().unwrap_or(0.0);
                    let m = at(i, j) * (1.0 - fx) * (1.0 - fy) + at(i + 1, j) * fx * (1.0 - fy) + at(i, j + 1) * (1.0 - fx) * fy + at(i + 1, j + 1) * fx * fy;
                    let lstep = local_step(r, m);
                    let routing_active = istep > 0 || (r >= SMALL_TOWN_RESCUE_MIN_R && lstep >= 2);
                    if !routing_active {
                        return (None, None);
                    }
                    let nibble = blend_routing_nibble(istep, lstep).max(1);
                    let pulse = (istep > 0).then_some(BuiltEdgePulse {
                        edge: e,
                        intensity_step: istep,
                        local_step: lstep,
                        routing_nibble: nibble,
                    });
                    (pulse, Some((e, nibble)))
                })
                .collect()
        } else {
            entries
                .par_iter()
                .map(|&(e, raw)| {
                    let istep = intensity_step(raw, spec.gate.min_threshold);
                    if istep == 0 {
                        return (None, None);
                    }
                    let nibble = ((f64::from(istep) * 15.0 / f64::from(INTENSITY_STEPS)).round() as u8).clamp(1, 15);
                    (
                        Some(BuiltEdgePulse {
                            edge: e,
                            intensity_step: istep,
                            local_step: 0,
                            routing_nibble: nibble,
                        }),
                        Some((e, nibble)),
                    )
                })
                .collect()
        };

        let mut pulse = Vec::new();
        let mut routing = Vec::new();
        for (p, r) in scored {
            if let Some(bp) = p {
                pulse.push(bp);
            }
            if let Some(rt) = r {
                routing.push(rt);
            }
        }
        pulse.par_sort_unstable_by_key(|p| p.edge);
        routing.par_sort_unstable_by_key(|&(e, _)| e);
        out.push(ScoredChannel { pulse, routing });
    }

    let mut tod_nibbles: HashMap<u32, [u8; 4]> = HashMap::with_capacity(edge_tod.len());
    for (edge, (sums, w)) in edge_tod {
        if w > 0.0 {
            let mut nibs = [0u8; 4];
            for p in 0..4 {
                nibs[p] = ((sums[p] / w).clamp(0.0, 1.0) * 15.0).round().clamp(0.0, 15.0) as u8;
            }
            tod_nibbles.insert(edge, nibs);
        }
    }

    (out, tod_nibbles)
}
