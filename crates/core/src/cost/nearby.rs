//! Per-graph spatial bitsets for traffic signals and stop signs near junctions.

use crate::graph::Graph;
use crate::kinds;
use rayon::prelude::*;
use std::sync::Arc;

pub(super) const MAX_CUSTOM_NEARBY: usize = 8;

/// Keep the lookup out of the search loop. Coordinates are rounded as in
/// crossing-data; signals can be on a neighbouring crosswalk or a separate
/// carriageway. A bit per junction adds no graph-format or sidecar dependency.
/// The radius graphs store `signals_within` for: Calm's `crossing_signal_radius`.
pub const SIGNAL_RADIUS_M: f32 = 25.0;

/// The rules `signals_within` bakes into a graph's stored `near_signals`,
/// recorded in its meta beside the radius. Bump it with any change to them
/// (what counts as busy, as a signal, the distance): a graph built under
/// other rules is then scanned instead of trusted. Measuring the short arc
/// across ±180° changed no label: older bits differ only within 25 m
/// of the date line, and a label would rescan every graph's junctions at its
/// first trip until the next rebuild.
pub const SIGNAL_RULES: u32 = 1;

fn cached_nearby<T>(cache: &std::sync::Mutex<Vec<(u32, Arc<T>)>>, key: u32, compute: impl FnOnce() -> T) -> Arc<T> {
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|e| e.0 == key) {
            let entry = guard.remove(pos);
            let bits = entry.1.clone();
            guard.push(entry);
            return bits;
        }
    }
    let computed = Arc::new(compute());
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|e| e.0 == key) {
        let entry = guard.remove(pos);
        let bits = entry.1.clone();
        guard.push(entry);
        return bits;
    }
    if guard.len() >= MAX_CUSTOM_NEARBY {
        guard.remove(0);
    }
    guard.push((key, computed.clone()));
    computed
}

/// A bit per junction: a signal within `radius` metres. Cached per graph
/// and radius so every model on the same graph shares the scan.
pub fn nearby_signals(g: &Graph, radius: f32) -> Arc<Vec<u32>> {
    if !radius.is_finite() || radius <= 0.0 {
        return Arc::new(Vec::new());
    }
    let key = radius.to_bits();
    if key == SIGNAL_RADIUS_M.to_bits() {
        return g
            .default_nearby_signals
            .get_or_init(|| Arc::new(stored_signals(g, radius).unwrap_or_else(|| signals_within(g, radius))))
            .clone();
    }
    cached_nearby(&g.custom_nearby_signals, key, || {
        stored_signals(g, radius).unwrap_or_else(|| signals_within(g, radius))
    })
}

/// The graph's own signals-near-junctions bits, when they were worked out
/// for this radius under these rules: no pass over every junction's
/// stretches at the first metric.
fn stored_signals(g: &Graph, radius: f32) -> Option<Vec<u32>> {
    let meta = g.meta();
    let made = &meta["near_signals"];
    let fits = made["radius"].as_f64() == Some(f64::from(radius))
        && made["rules"].as_u64() == Some(u64::from(SIGNAL_RULES))
        && g.near_signals.len() == g.n_nodes().div_ceil(32);
    fits.then(|| g.near_signals.to_vec())
}

/// Junctions near a stop that halts a busy street's traffic, one bit each,
/// cached per graph like `nearby_signals`.
pub(super) fn nearby_stops(g: &Graph, radius: f32) -> Arc<(Vec<u32>, Vec<u32>)> {
    if !radius.is_finite() || radius <= 0.0 {
        return Arc::new((Vec::new(), Vec::new()));
    }
    let key = radius.to_bits();
    if key == SIGNAL_RADIUS_M.to_bits() {
        return g
            .default_nearby_stops
            .get_or_init(|| Arc::new((stops_within(g, radius, true), stops_within(g, radius, false))))
            .clone();
    }
    cached_nearby(&g.custom_nearby_stops, key, || (stops_within(g, radius, true), stops_within(g, radius, false)))
}

pub(super) fn bit(bits: &[u32], v: u32) -> bool {
    bits.get(v as usize / 32).is_some_and(|w| w & (1 << (v % 32)) != 0)
}

/// Longitude step in the rounded crossing coordinates (1e-5 degrees).
fn rounded_longitude_delta(from: i32, to: i32) -> f64 {
    let d = f64::from(to) - f64::from(from);
    // Keep normal distance calculations bit-for-bit, without a unit round trip.
    if d > 18_000_000.0 {
        d - 36_000_000.0
    } else if d <= -18_000_000.0 {
        d + 36_000_000.0
    } else {
        d
    }
}

fn rounded_node(g: &Graph, v: u32) -> [i32; 2] {
    g.node_coord[v as usize].map(|x| (x as f64 / 100.0).round() as i32)
}

fn nodes_within(g: &Graph, radius: f32, mut targets: Vec<(i32, i32)>, min_junction_level: u8, min_d2: Option<f64>) -> Vec<u32> {
    targets.sort_unstable();
    let pad = (f64::from(radius) / 1.1054).ceil() as i64;
    let radius2 = (radius as f64).powi(2);
    (0..g.n_nodes().div_ceil(32))
        .into_par_iter()
        .map(|word| {
            let mut bits = 0;
            for v in word * 32..((word + 1) * 32).min(g.n_nodes()) {
                if !g.out_arcs(v as u32).iter().any(|&a| g.way_level_of(a) >= min_junction_level) {
                    continue;
                }
                let [x, y] = rounded_node(g, v as u32);
                let kx = (y as f64 * 1e-5).to_radians().cos() * 1.1132;
                let lo_y = i64::from(y).saturating_sub(pad);
                let hi_y = i64::from(y).saturating_add(pad);
                let lo = targets.partition_point(|p| i64::from(p.0) < lo_y);
                let hi = targets.partition_point(|p| i64::from(p.0) <= hi_y);
                if targets[lo..hi].iter().any(|&(ty, tx)| {
                    let dx = rounded_longitude_delta(x, tx) * kx;
                    let dy = (i64::from(ty) - i64::from(y)) as f64 * 1.1054;
                    let d2 = dx * dx + dy * dy;
                    d2 <= radius2 && min_d2.is_none_or(|own2| d2 >= own2)
                }) {
                    bits |= 1 << (v % 32);
                }
            }
            bits
        })
        .collect()
}

/// Stop-sign crossing rule: an all-way stop within the radius,
/// or a stop sign on the busy street (a node whose every stretch is busy)
/// 3 m to the radius away (an approach stop: `all` false). A bare stop sign
/// on the junction itself doesn't say whose traffic stops.
pub(super) fn stops_within(g: &Graph, radius: f32, all_way: bool) -> Vec<u32> {
    if !radius.is_finite() || radius <= 0.0 {
        return Vec::new();
    }
    let targets: Vec<(i32, i32)> = (0..g.n_nodes() as u32)
        .filter_map(|v| {
            let f = g.node_flags[v as usize];
            if f & u32::from(kinds::N_STOP) == 0 {
                return None;
            }
            let all = f & u32::from(kinds::N_STOP_ALL) != 0;
            let arcs = g.out_arcs(v);
            let on_busy = !arcs.is_empty() && arcs.iter().all(|&a| g.way_level_of(a) == kinds::BUSY);
            (if all_way { all } else { on_busy && !all }).then(|| {
                let p = rounded_node(g, v);
                (p[1], p[0])
            })
        })
        .collect();
    let min_d2 = if all_way { None } else { Some(3.0f64.powi(2)) };
    nodes_within(g, radius, targets, kinds::BUSY, min_d2)
}

/// A bit per junction (u32 words): a signal within `radius` metres.
pub fn signals_within(g: &Graph, radius: f32) -> Vec<u32> {
    if !radius.is_finite() || radius <= 0.0 {
        return Vec::new();
    }
    let targets: Vec<(i32, i32)> = (0..g.n_nodes() as u32)
        .filter(|&v| g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0)
        .map(|v| {
            let p = rounded_node(g, v);
            (p[1], p[0])
        })
        .collect();
    nodes_within(g, radius, targets, kinds::MODERATE, None)
}
