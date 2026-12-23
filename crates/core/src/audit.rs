//! Route auditing (ranked hazard and stress hotspots) and local bypass repair
//! over matched graph runs (`POST /v1/annotate` and `sidewinder annotate`).
//!
//! All hotspots are strictly derived from measured graph facts (traffic level,
//! bike/walk infrastructure, crossing signalization, road class, explicit OSM
//! surface tags, and finite graph elevation) — unmapped surfaces and missing
//! elevations are never flagged as hazards.

use crate::cost::{Metric, Overlay};
use crate::crossings::{self, Index as CrossingIndex};
use crate::geo::haversine;
use crate::graph::{self, Graph};
use crate::kinds::{self, RoadClass, SurfaceKind};
use crate::matching::Run;
use crate::route::{self, Piece, Route};
use crate::search::{Search, SearchControl, SearchStopped, Snap};
use crate::snap;
use crate::summary::{self, RouteSummary, SummaryLeg, infra_bucket, tenth, traffic_level_of};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

/// Default and maximum hotspot count emitted by route auditing.
pub const DEFAULT_MAX_HOTSPOTS: usize = 10;
pub const MAX_HOTSPOTS_CAP: usize = 20;

/// Default and maximum number of local bypass repairs accepted per request.
pub const DEFAULT_MAX_FIXES: usize = 3;
pub const MAX_FIXES_CAP: usize = 5;

/// Default and maximum cumulative extra duration (seconds) across all accepted fixes.
pub const DEFAULT_MAX_EXTRA_DURATION_S: f64 = 420.0;
pub const MAX_EXTRA_DURATION_CAP_S: f64 = 1800.0;

/// Default and maximum extra duration (seconds) for any single repair fix.
pub const DEFAULT_MAX_FIX_EXTRA_DURATION_S: f64 = 180.0;
pub const MAX_FIX_EXTRA_DURATION_CAP_S: f64 = 600.0;

/// Per-fix local search cap (settled directions) so a pathological candidate
/// bypass never stalls an annotate request.
pub const REPAIR_PER_FIX_SETTLED: usize = 250_000;

/// Hotspot detection thresholds.
const UNPROTECTED_BUSY_MERGE_GAP_M: f64 = 25.0;
const UNPROTECTED_BUSY_MIN_M: f64 = 30.0;
const STEPS_MERGE_GAP_M: f64 = 5.0;
const ROUGH_SURFACE_MERGE_GAP_M: f64 = 15.0;
const ROUGH_SURFACE_MIN_M: f64 = 25.0;
const STEEP_GRADE_PCT: f64 = 7.0;
const STEEP_CONTINUE_PCT: f64 = 5.0;
const STEEP_MIN_M: f64 = 50.0;
const STEEP_GAP_M: f64 = 20.0;

/// Upstream/downstream padding when picking repair entry and exit anchors.
const ANCHOR_PAD_M: f64 = 200.0;
const ANCHOR_WIDE_PAD_M: f64 = 380.0;

/// Category of a detected route hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotspotKind {
    RoughSurface,
    SteepClimb,
    Steps,
    UnprotectedBusy,
    UnsignalizedCrossing,
}

/// Severity tier of a detected route hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HotspotSeverity {
    High,
    Medium,
}

/// A ranked problem stretch or hazard detected along matched route runs.
///
/// Field ordering follows ASCII camelCase order so direct JSON serialization
/// matches `serde_json::Value` key ordering byte-for-byte.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hotspot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ascent: Option<f64>,
    pub bbox: [f64; 4],
    pub coord: [f64; 2],
    pub distance: f64,
    pub duration: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grade_pct: Option<f64>,
    pub id: String,
    pub input_span: [usize; 2],
    pub kind: HotspotKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lanes: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maxspeed: Option<f64>,
    pub rank: u32,
    pub score: f64,
    pub severity: HotspotSeverity,
    pub street: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

/// Precomputed crossing aligned to both raw group coordinates and input line indices.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditCrossing {
    pub input_index: usize,
    pub raw_index: usize,
    pub coord: [f64; 2],
    pub street: String,
    pub light: bool,
    pub stop: Option<String>,
    pub kind: String,
    pub level: u8,
    pub facts: crossings::Facts,
}

/// Options controlling route auditing (`hotspots[]`).
#[derive(Clone, Copy, Debug)]
pub struct AuditOptions {
    pub max_hotspots: usize,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            max_hotspots: DEFAULT_MAX_HOTSPOTS,
        }
    }
}

/// Options controlling local bypass repair (`repairs[]`).
#[derive(Clone, Copy, Debug)]
pub struct RepairOptions {
    pub max_fixes: usize,
    pub max_extra_duration: f64,
    pub max_fix_extra_duration: f64,
}

impl Default for RepairOptions {
    fn default() -> Self {
        Self {
            max_fixes: DEFAULT_MAX_FIXES,
            max_extra_duration: DEFAULT_MAX_EXTRA_DURATION_S,
            max_fix_extra_duration: DEFAULT_MAX_FIX_EXTRA_DURATION_S,
        }
    }
}

/// Measured deltas (`bypass - original`) for a single accepted repair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairDelta {
    pub ascent: f64,
    pub busy_meters: f64,
    pub distance: f64,
    pub duration: f64,
    pub unprotected_busy_meters: f64,
    pub unsignalized_busy_crossings: i32,
}

impl RepairDelta {
    pub fn between(original: &RouteSummary, bypass: &RouteSummary) -> Self {
        Self {
            ascent: tenth(bypass.ascent - original.ascent),
            busy_meters: tenth(bypass.traffic.busy.meters - original.traffic.busy.meters),
            distance: tenth(bypass.distance - original.distance),
            duration: tenth(bypass.duration - original.duration),
            unprotected_busy_meters: tenth(bypass.infra.unprotected_busy.meters - original.infra.unprotected_busy.meters),
            unsignalized_busy_crossings: bypass.crossings.busy_unsignalized as i32 - original.crossings.busy_unsignalized as i32,
        }
    }
}

/// An accepted local bypass repair alongside its raw `Route` for formatting
/// (GeoJSON, polyline/polyline6, turn steps, or GPX).
pub struct PlannedRepair {
    pub hotspot_id: String,
    pub hotspot_kind: HotspotKind,
    pub street: String,
    pub replace_span: [usize; 2],
    pub group_idx: usize,
    pub replace_piece_range: [usize; 2],
    pub original_summary: RouteSummary,
    pub bypass_summary: RouteSummary,
    pub delta: RepairDelta,
    pub bypass_route: Route,
}

/// Aggregate summary comparing the full repaired track against the original matched runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairSummary {
    pub busy_meters_avoided: f64,
    pub fix_count: usize,
    pub summary: RouteSummary,
    pub total_extra_distance: f64,
    pub total_extra_duration: f64,
    pub unprotected_busy_meters_avoided: f64,
    pub unsignalized_crossings_avoided: i32,
}

/// Combined output of auditing and optional local bypass repair.
pub struct AuditAndRepair {
    pub hotspots: Vec<Hotspot>,
    pub repairs: Vec<PlannedRepair>,
    pub repair_summary: RepairSummary,
    pub repaired_groups: Vec<Route>,
    pub repaired_coords: Vec<[f64; 2]>,
    pub repaired_ele: Vec<f32>,
    pub settled: usize,
}

#[derive(Clone)]
struct GroupPiece {
    run_idx: usize,
    piece_idx: usize,
    de: u32,
    edge: u32,
    len: f64,
    secs: f64,
    coord_from: usize,
    coord_to: usize,
    cum_from: f64,
    cum_to: f64,
    tail_real: bool,
    head_real: bool,
}

struct GroupView<'a> {
    runs: &'a [Run],
    coords: Vec<[f64; 2]>,
    ele: Vec<f32>,
    cum: Vec<f64>,
    table: Vec<(f64, f64)>,
    pieces: Vec<GroupPiece>,
    input_lo: usize,
    input_hi: usize,
}

impl<'a> GroupView<'a> {
    fn new(runs: &'a [Run], n_points: usize) -> Self {
        let mut coords: Vec<[f64; 2]> = Vec::new();
        let mut ele: Vec<f32> = Vec::new();
        let mut table: Vec<(f64, f64)> = Vec::new();
        let mut cum: Vec<f64> = Vec::new();
        let mut pieces: Vec<GroupPiece> = Vec::new();

        for (ri, run) in runs.iter().enumerate() {
            let same_point = coords.last().zip(run.route.coords.first()).is_some_and(|(a, b)| a == b);
            let skip = usize::from(same_point);
            let offset = coords.len().saturating_sub(skip);
            let run_start_cum = if cum.is_empty() { 0.0 } else { *cum.last().unwrap() };

            for (idx, (&c, &z)) in run.route.coords.iter().zip(&run.route.ele).enumerate().skip(skip) {
                if let Some(&prev) = coords.last() {
                    cum.push(cum.last().unwrap() + haversine(prev, c));
                } else {
                    cum.push(0.0);
                }
                coords.push(c);
                ele.push(z);
                let _ = idx;
            }
            if run.route.coords.is_empty() {
                continue;
            }
            if cum.is_empty() {
                cum.push(0.0);
            }
            for &(d, at) in &run.table {
                table.push((run_start_cum + d, at));
            }
            for (pi, p) in run.route.pieces.iter().enumerate() {
                let cf = offset + run.route.piece_first[pi];
                let ct = cf + p.pts.len().saturating_sub(1);
                let cf_clamped = cf.min(cum.len().saturating_sub(1));
                let ct_clamped = ct.min(cum.len().saturating_sub(1));
                pieces.push(GroupPiece {
                    run_idx: ri,
                    piece_idx: pi,
                    de: p.de,
                    edge: p.de >> 1,
                    len: p.len.max(0.0),
                    secs: p.secs.max(0.0),
                    coord_from: cf_clamped,
                    coord_to: ct_clamped,
                    cum_from: cum[cf_clamped],
                    cum_to: cum[ct_clamped],
                    tail_real: p.tail_real,
                    head_real: p.head_real,
                });
            }
        }

        let last = n_points.saturating_sub(1);
        let input_lo = runs.first().map_or(0, |r| (r.from.floor() as usize).min(last));
        let input_hi = runs.last().map_or(last, |r| (r.to.ceil() as usize).min(last));

        Self {
            runs,
            coords,
            ele,
            cum,
            table,
            pieces,
            input_lo,
            input_hi,
        }
    }

    fn input_pos_at_cum(&self, d: f64) -> f64 {
        if self.table.is_empty() {
            return self.input_lo as f64;
        }
        let c = self.table.partition_point(|e| e.0 < d);
        if c == 0 {
            return self.table[0].1;
        }
        if c == self.table.len() {
            return self.table[c - 1].1;
        }
        let (a, b) = (self.table[c - 1], self.table[c]);
        if (b.0 - a.0).abs() <= 1e-12 {
            a.1
        } else {
            a.1 + (b.1 - a.1) * (d - a.0) / (b.0 - a.0)
        }
    }

    fn input_index(&self, raw_coord_idx: usize) -> usize {
        if self.cum.is_empty() {
            return self.input_lo;
        }
        let ci = raw_coord_idx.min(self.cum.len() - 1);
        let at = self.input_pos_at_cum(self.cum[ci]);
        let whole = at.floor();
        (if at - whole <= 0.5 { whole } else { whole + 1.0 } as usize).clamp(self.input_lo, self.input_hi)
    }

    fn piece(&self, idx: usize) -> &Piece {
        let gp = &self.pieces[idx];
        &self.runs[gp.run_idx].route.pieces[gp.piece_idx]
    }

    fn start_snap(&self, idx: usize, g: &Graph) -> Snap {
        let gp = &self.pieces[idx];
        if !gp.tail_real {
            return self.runs[gp.run_idx].start;
        }
        let edge = gp.edge;
        let n_pts = g.edge_points(edge as usize).len();
        let (seg, t) = if gp.de & 1 == 0 { (0, 0.0) } else { (n_pts.saturating_sub(2) as u32, 1.0) };
        Snap {
            original: None,
            ..snap::snap_at(g, edge, seg, t, 0.0)
        }
    }

    fn end_snap(&self, idx: usize, g: &Graph) -> Snap {
        let gp = &self.pieces[idx];
        if !gp.head_real {
            return self.runs[gp.run_idx].end;
        }
        let edge = gp.edge;
        let n_pts = g.edge_points(edge as usize).len();
        let (seg, t) = if gp.de & 1 == 0 { (n_pts.saturating_sub(2) as u32, 1.0) } else { (0, 0.0) };
        Snap {
            original: None,
            ..snap::snap_at(g, edge, seg, t, 0.0)
        }
    }

    fn slice_route(&self, start_piece: usize, end_piece: usize) -> Route {
        let pieces: Vec<Piece> = (start_piece..=end_piece).map(|i| self.piece(i).clone()).collect();
        rebuild_route(pieces)
    }
}

fn rebuild_route(pieces: Vec<Piece>) -> Route {
    let mut coords: Vec<[f64; 2]> = Vec::new();
    let mut ele: Vec<f32> = Vec::new();
    let mut piece_first: Vec<usize> = Vec::with_capacity(pieces.len());
    let mut distance = 0.0f64;
    let mut time = 0.0f64;

    for p in &pieces {
        distance += p.len.max(0.0);
        time += p.secs.max(0.0);
        if coords.is_empty() {
            piece_first.push(0);
            coords.extend_from_slice(&p.pts);
            ele.extend_from_slice(&p.ele);
        } else {
            piece_first.push(coords.len() - 1);
            if p.pts.len() > 1 {
                coords.extend_from_slice(&p.pts[1..]);
                ele.extend_from_slice(&p.ele[1..]);
            }
        }
    }
    let (ascent, descent) = route::climbing(&ele);
    Route {
        pieces,
        sides: Vec::new(),
        piece_first,
        coords,
        ele,
        distance,
        time,
        weight: 0.0,
        ascent,
        descent,
        settled: 0,
        cap_skipped: false,
    }
}

#[derive(Clone)]
struct Candidate {
    hotspot: Hotspot,
    group_idx: usize,
    start_piece: usize,
    end_piece: usize,
    flagged_edges: Vec<u32>,
    crossing_is_turn: bool,
    repair_tier: u8, // 0 = high {unprotected_busy, unsignalized_crossing, steps}, 1 = med those, 2 = steep_climb, 3 = audit-only
}

fn round5(x: f64) -> f64 {
    (x * 1e5).round() / 1e5 + 0.0
}

fn round5_coord(p: [f64; 2]) -> [f64; 2] {
    [round5(p[0]), round5(p[1])]
}

fn bbox_of(coords: &[[f64; 2]]) -> [f64; 4] {
    let Some(&first) = coords.first() else {
        return [0.0, 0.0, 0.0, 0.0];
    };
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first[0], first[1], first[0], first[1]);
    for &p in &coords[1..] {
        min_x = min_x.min(p[0]);
        min_y = min_y.min(p[1]);
        max_x = max_x.max(p[0]);
        max_y = max_y.max(p[1]);
    }
    [round5(min_x), round5(min_y), round5(max_x), round5(max_y)]
}

fn dominant_street(g: &Graph, view: &GroupView, idxs: &[usize]) -> String {
    let mut totals: Vec<(&str, f64, usize)> = Vec::new();
    for (order, &idx) in idxs.iter().enumerate() {
        let gp = &view.pieces[idx];
        let w = g.way_of(gp.de);
        let name_id = if w.name != 0 {
            w.name
        } else {
            g.path_name(gp.edge).map_or(0, |pn| pn.beside)
        };
        let name = g.name(name_id);
        if name.is_empty() {
            continue;
        }
        if let Some(entry) = totals.iter_mut().find(|e| e.0 == name) {
            entry.1 += gp.len;
        } else {
            totals.push((name, gp.len, order));
        }
    }
    totals.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2)));
    totals.first().map(|(s, _, _)| (*s).to_string()).unwrap_or_default()
}

fn piece_posted_kmh(w: &graph::WayInfo) -> Option<f32> {
    [w.maxspeed_fwd, w.maxspeed_bwd]
        .into_iter()
        .filter(|v| v.is_finite() && *v > 0.0)
        .reduce(f32::max)
}

fn surface_name_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> &'static str {
    let surface_id = if !m.is_car() && !m.p.foot {
        let way = g.edge_way((de >> 1) as usize);
        g.facility_of(way, w.infra, de)
            .filter(|f| f.surface != 0 && !g.name(f.surface).is_empty())
            .map_or(w.surface, |f| f.surface)
    } else {
        w.surface
    };
    g.name(surface_id).trim()
}

fn is_flagged_rough_surface(surface: &str) -> bool {
    if surface.is_empty() {
        return false;
    }
    let lowered;
    let s = if surface.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = surface.to_ascii_lowercase();
        lowered.as_str()
    } else {
        surface
    };
    kinds::is_rough(s) || kinds::classify_surface(s) == SurfaceKind::Unpaved
}

fn road_danger(g: &Graph, de: u32, w: &graph::WayInfo) -> (f64, Option<u16>, Option<f64>) {
    let posted = piece_posted_kmh(w);
    let facts = crossings::way_facts(g, de);
    let lanes_u8 = facts.lanes.map(|l| l.min(u8::MAX as u16) as u8);
    let pts = kinds::traffic_points(w.rc(), posted, lanes_u8);
    let danger = 1.0 + f64::from((pts - 2.0).max(0.0));
    (danger, facts.lanes, facts.maxspeed)
}

fn repair_tier_for(kind: HotspotKind, severity: HotspotSeverity) -> u8 {
    match (kind, severity) {
        (HotspotKind::UnprotectedBusy | HotspotKind::UnsignalizedCrossing | HotspotKind::Steps, HotspotSeverity::High) => 0,
        (HotspotKind::UnprotectedBusy | HotspotKind::UnsignalizedCrossing | HotspotKind::Steps, HotspotSeverity::Medium) => 1,
        (HotspotKind::SteepClimb, _) => 2,
        (HotspotKind::RoughSurface, _) => 3,
    }
}

/// Group contiguous runs with `flag(piece_idx) == true`, bridging non-matching
/// gaps up to `max_gap_m`. Returns `(start_piece, end_piece, matching_indices)`.
fn merge_flagged_runs(pieces: &[GroupPiece], max_gap_m: f64, mut flag: impl FnMut(usize, &GroupPiece) -> bool) -> Vec<(usize, usize, Vec<usize>)> {
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize, Vec<usize>, f64)> = None;
    for (i, gp) in pieces.iter().enumerate() {
        if gp.len < 0.01 {
            continue;
        }
        if flag(i, gp) {
            match &mut cur {
                Some((_, end, matched, gap)) if *gap <= max_gap_m => {
                    *end = i;
                    matched.push(i);
                    *gap = 0.0;
                }
                Some((s, e, matched, _)) => {
                    out.push((*s, *e, std::mem::take(matched)));
                    cur = Some((i, i, vec![i], 0.0));
                }
                None => cur = Some((i, i, vec![i], 0.0)),
            }
        } else if let Some((_, _, _, gap)) = &mut cur {
            *gap += gp.len;
            if *gap > max_gap_m {
                let (s, e, matched, _) = cur.take().unwrap();
                out.push((s, e, matched));
            }
        }
    }
    if let Some((s, e, matched, _)) = cur {
        out.push((s, e, matched));
    }
    out
}

fn detect_unprotected_busy(g: &Graph, m: &Metric, group_idx: usize, view: &GroupView, out: &mut Vec<Candidate>) {
    let spans = merge_flagged_runs(&view.pieces, UNPROTECTED_BUSY_MERGE_GAP_M, |_, gp| {
        let w = g.way_of(gp.de);
        let lv = traffic_level_of(g, m, &w, gp.de);
        infra_bucket(m, &w, gp.de, lv) == 3
    });
    for (start_piece, end_piece, matched) in spans {
        let distance: f64 = matched.iter().map(|&i| view.pieces[i].len).sum();
        if distance < UNPROTECTED_BUSY_MIN_M {
            continue;
        }
        let duration: f64 = matched.iter().map(|&i| view.pieces[i].secs).sum();
        let mut weighted_danger = 0.0;
        let mut max_danger = 0.0f64;
        let mut worst_lanes: Option<u16> = None;
        let mut worst_speed: Option<f64> = None;
        let mut flagged_edges: Vec<u32> = Vec::with_capacity(matched.len());
        for &i in &matched {
            let gp = &view.pieces[i];
            let w = g.way_of(gp.de);
            let (danger, lanes, maxspeed) = road_danger(g, gp.de, &w);
            weighted_danger += gp.len * danger;
            max_danger = max_danger.max(danger);
            if let Some(l) = lanes {
                worst_lanes = Some(worst_lanes.map_or(l, |cur| cur.max(l)));
            }
            if let Some(s) = maxspeed {
                worst_speed = Some(worst_speed.map_or(s, |cur| cur.max(s)));
            }
            if !flagged_edges.contains(&gp.edge) {
                flagged_edges.push(gp.edge);
            }
        }
        let score = tenth(weighted_danger);
        let severity = if score >= 250.0 || (max_danger >= 3.0 && distance >= 50.0) {
            HotspotSeverity::High
        } else {
            HotspotSeverity::Medium
        };
        let cf = view.pieces[start_piece].coord_from;
        let ct = view.pieces[end_piece].coord_to;
        let coords = &view.coords[cf..=ct];
        let in_a = view.input_index(cf);
        let in_b = view.input_index(ct).max(in_a);
        let street = dominant_street(g, view, &matched);
        let coord = round5_coord(coords[coords.len() / 2]);
        let kind = HotspotKind::UnprotectedBusy;
        out.push(Candidate {
            hotspot: Hotspot {
                ascent: None,
                bbox: bbox_of(coords),
                coord,
                distance: tenth(distance),
                duration: tenth(duration),
                grade_pct: None,
                id: String::new(),
                input_span: [in_a, in_b],
                kind,
                lanes: worst_lanes,
                maxspeed: worst_speed,
                rank: 0,
                score,
                severity,
                street,
                surface: None,
            },
            group_idx,
            start_piece,
            end_piece,
            flagged_edges,
            crossing_is_turn: false,
            repair_tier: repair_tier_for(kind, severity),
        });
    }
}

fn detect_steps(g: &Graph, m: &Metric, group_idx: usize, view: &GroupView, out: &mut Vec<Candidate>) {
    let spans = merge_flagged_runs(&view.pieces, STEPS_MERGE_GAP_M, |_, gp| g.way_of(gp.de).rc() == RoadClass::Steps);
    for (start_piece, end_piece, matched) in spans {
        let distance: f64 = matched.iter().map(|&i| view.pieces[i].len).sum();
        if distance < 1.0 {
            continue;
        }
        let duration: f64 = matched.iter().map(|&i| view.pieces[i].secs).sum();
        let flagged_edges: Vec<u32> = {
            let mut edges = Vec::new();
            for &i in &matched {
                let e = view.pieces[i].edge;
                if !edges.contains(&e) {
                    edges.push(e);
                }
            }
            edges
        };
        let high = !m.p.foot || m.p.step_free || m.p.cargo;
        let severity = if high { HotspotSeverity::High } else { HotspotSeverity::Medium };
        let base = if !m.p.foot || m.p.step_free {
            if m.p.cargo { 450.0 } else { 320.0 }
        } else {
            110.0
        };
        let score = tenth(base + distance * 2.0);
        let cf = view.pieces[start_piece].coord_from;
        let ct = view.pieces[end_piece].coord_to;
        let coords = &view.coords[cf..=ct];
        let in_a = view.input_index(cf);
        let in_b = view.input_index(ct).max(in_a);
        let street = dominant_street(g, view, &matched);
        let kind = HotspotKind::Steps;
        out.push(Candidate {
            hotspot: Hotspot {
                ascent: None,
                bbox: bbox_of(coords),
                coord: round5_coord(coords[0]),
                distance: tenth(distance),
                duration: tenth(duration),
                grade_pct: None,
                id: String::new(),
                input_span: [in_a, in_b],
                kind,
                lanes: None,
                maxspeed: None,
                rank: 0,
                score,
                severity,
                street,
                surface: None,
            },
            group_idx,
            start_piece,
            end_piece,
            flagged_edges,
            crossing_is_turn: false,
            repair_tier: repair_tier_for(kind, severity),
        });
    }
}

fn detect_rough_surfaces(g: &Graph, m: &Metric, group_idx: usize, view: &GroupView, out: &mut Vec<Candidate>) {
    let spans = merge_flagged_runs(&view.pieces, ROUGH_SURFACE_MERGE_GAP_M, |_, gp| {
        let w = g.way_of(gp.de);
        is_flagged_rough_surface(surface_name_of(g, m, &w, gp.de))
    });
    for (start_piece, end_piece, matched) in spans {
        let distance: f64 = matched.iter().map(|&i| view.pieces[i].len).sum();
        if distance < ROUGH_SURFACE_MIN_M {
            continue;
        }
        let duration: f64 = matched.iter().map(|&i| view.pieces[i].secs).sum();
        let mut surf_totals: Vec<(&str, f64)> = Vec::new();
        let mut flagged_edges = Vec::new();
        for &i in &matched {
            let gp = &view.pieces[i];
            let w = g.way_of(gp.de);
            let s = surface_name_of(g, m, &w, gp.de);
            if let Some(entry) = surf_totals.iter_mut().find(|e| e.0 == s) {
                entry.1 += gp.len;
            } else {
                surf_totals.push((s, gp.len));
            }
            if !flagged_edges.contains(&gp.edge) {
                flagged_edges.push(gp.edge);
            }
        }
        surf_totals.sort_by(|a, b| b.1.total_cmp(&a.1));
        let surface = surf_totals.first().map(|(s, _)| (*s).to_ascii_lowercase());
        let severity = if distance >= 250.0 { HotspotSeverity::High } else { HotspotSeverity::Medium };
        let score = tenth(distance * 0.5);
        let cf = view.pieces[start_piece].coord_from;
        let ct = view.pieces[end_piece].coord_to;
        let coords = &view.coords[cf..=ct];
        let in_a = view.input_index(cf);
        let in_b = view.input_index(ct).max(in_a);
        let street = dominant_street(g, view, &matched);
        let kind = HotspotKind::RoughSurface;
        out.push(Candidate {
            hotspot: Hotspot {
                ascent: None,
                bbox: bbox_of(coords),
                coord: round5_coord(coords[coords.len() / 2]),
                distance: tenth(distance),
                duration: tenth(duration),
                grade_pct: None,
                id: String::new(),
                input_span: [in_a, in_b],
                kind,
                lanes: None,
                maxspeed: None,
                rank: 0,
                score,
                severity,
                street,
                surface,
            },
            group_idx,
            start_piece,
            end_piece,
            flagged_edges,
            crossing_is_turn: false,
            repair_tier: repair_tier_for(kind, severity),
        });
    }
}

fn detect_steep_climbs(g: &Graph, group_idx: usize, view: &GroupView, out: &mut Vec<Candidate>) {
    let n = view.coords.len();
    if n < 2 || view.ele.len() != n {
        return;
    }
    let mut raw_climbs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 1 < n {
        let (z0, z1) = (view.ele[i], view.ele[i + 1]);
        let d = view.cum[i + 1] - view.cum[i];
        if !z0.is_finite() || !z1.is_finite() || d <= 0.0 {
            i += 1;
            continue;
        }
        let grade = 100.0 * f64::from(z1 - z0) / d;
        if grade < STEEP_GRADE_PCT {
            i += 1;
            continue;
        }
        let start = i;
        let mut best_end = i + 1;
        let mut gap = 0.0;
        let mut j = i + 1;
        while j + 1 < n {
            let (za, zb) = (view.ele[j], view.ele[j + 1]);
            let seg_d = view.cum[j + 1] - view.cum[j];
            if !za.is_finite() || !zb.is_finite() {
                break;
            }
            if seg_d <= 0.0 {
                j += 1;
                continue;
            }
            let seg_grade = 100.0 * f64::from(zb - za) / seg_d;
            let total_d = view.cum[j + 1] - view.cum[start];
            let total_gain = f64::from(zb - view.ele[start]);
            let total_grade = if total_d > 0.0 { 100.0 * total_gain / total_d } else { 0.0 };
            if seg_grade >= STEEP_CONTINUE_PCT || (total_grade >= STEEP_GRADE_PCT && gap + seg_d <= STEEP_GAP_M) {
                if seg_grade >= STEEP_CONTINUE_PCT {
                    best_end = j + 1;
                    gap = 0.0;
                } else {
                    gap += seg_d;
                }
                j += 1;
            } else {
                break;
            }
        }
        if let Some(prev) = raw_climbs.last_mut()
            && view.cum[start] - view.cum[prev.1] <= STEEP_GAP_M
        {
            let merged_d = view.cum[best_end] - view.cum[prev.0];
            let merged_gain = f64::from(view.ele[best_end] - view.ele[prev.0]);
            if merged_d > 0.0 && 100.0 * merged_gain / merged_d >= STEEP_GRADE_PCT {
                prev.1 = best_end;
                i = best_end;
                continue;
            }
        }
        raw_climbs.push((start, best_end));
        i = best_end;
    }

    for (cf, ct) in raw_climbs {
        let distance = view.cum[ct] - view.cum[cf];
        let ascent = f64::from(view.ele[ct] - view.ele[cf]);
        if distance < STEEP_MIN_M || ascent <= 0.0 {
            continue;
        }
        let grade_pct = 100.0 * ascent / distance;
        if grade_pct < STEEP_GRADE_PCT {
            continue;
        }
        let overlapping: Vec<usize> = view
            .pieces
            .iter()
            .enumerate()
            .filter(|(_, gp)| gp.len >= 0.01 && gp.coord_to > cf && gp.coord_from < ct)
            .map(|(idx, _)| idx)
            .collect();
        let (start_piece, end_piece) = match (overlapping.first(), overlapping.last()) {
            (Some(&a), Some(&b)) => (a, b),
            _ => continue,
        };
        let duration: f64 = overlapping
            .iter()
            .map(|&idx| {
                let gp = &view.pieces[idx];
                let full_d = gp.cum_to - gp.cum_from;
                if full_d > 0.0 {
                    let lo = gp.cum_from.max(view.cum[cf]);
                    let hi = gp.cum_to.min(view.cum[ct]);
                    gp.secs * ((hi - lo).max(0.0) / full_d)
                } else {
                    0.0
                }
            })
            .sum();
        let mut flagged_edges = Vec::new();
        for &idx in &overlapping {
            let e = view.pieces[idx].edge;
            if !flagged_edges.contains(&e) {
                flagged_edges.push(e);
            }
        }
        let severity = if grade_pct >= 10.0 || (grade_pct >= 8.0 && distance >= 100.0) {
            HotspotSeverity::High
        } else {
            HotspotSeverity::Medium
        };
        let score = tenth(distance * (grade_pct / STEEP_GRADE_PCT));
        let coords = &view.coords[cf..=ct];
        let in_a = view.input_index(cf);
        let in_b = view.input_index(ct).max(in_a);
        let street = dominant_street(g, view, &overlapping);
        let kind = HotspotKind::SteepClimb;
        out.push(Candidate {
            hotspot: Hotspot {
                ascent: Some(tenth(ascent)),
                bbox: bbox_of(coords),
                coord: round5_coord(coords[0]),
                distance: tenth(distance),
                duration: tenth(duration),
                grade_pct: Some(tenth(grade_pct)),
                id: String::new(),
                input_span: [in_a, in_b],
                kind,
                lanes: None,
                maxspeed: None,
                rank: 0,
                score,
                severity,
                street,
                surface: None,
            },
            group_idx,
            start_piece,
            end_piece,
            flagged_edges,
            crossing_is_turn: false,
            repair_tier: repair_tier_for(kind, severity),
        });
    }
}

fn detect_unsignalized_crossings(group_idx: usize, view: &GroupView, crossings: &[AuditCrossing], out: &mut Vec<Candidate>) {
    for c in crossings {
        if c.light || c.level != kinds::BUSY || c.stop.as_deref() == Some("all") {
            continue;
        }
        let multilane = c.facts.lanes.is_some_and(|l| l >= 4);
        let fast = c.facts.maxspeed.is_some_and(|s| s >= 50.0);
        let major = matches!(
            c.facts.class,
            "motorway" | "trunk" | "primary" | "motorway_link" | "trunk_link" | "primary_link"
        );
        let high = multilane || fast || major;
        let stop_discount = if c.stop.as_deref() == Some("approach") { 0.85 } else { 1.0 };
        let danger = 1.0 + if multilane { 1.0 } else { 0.0 } + if fast { 1.0 } else { 0.0 } + if major { 0.75 } else { 0.0 };
        let score = tenth((if high { 180.0 + danger * 40.0 } else { 100.0 + danger * 25.0 }) * stop_discount);
        let severity = if high { HotspotSeverity::High } else { HotspotSeverity::Medium };

        // Map the crossing's raw coordinate index onto the piece(s) containing it.
        let mut touching: Vec<usize> = view
            .pieces
            .iter()
            .enumerate()
            .filter(|(_, gp)| gp.len >= 0.01 && gp.coord_from <= c.raw_index && c.raw_index <= gp.coord_to)
            .map(|(idx, _)| idx)
            .collect();
        if touching.is_empty()
            && !view.pieces.is_empty()
            && let Some((idx, _)) = view
                .pieces
                .iter()
                .enumerate()
                .min_by_key(|(_, gp)| gp.coord_from.abs_diff(c.raw_index).min(gp.coord_to.abs_diff(c.raw_index)))
        {
            touching.push(idx);
        }
        let Some(&start_piece) = touching.first() else {
            continue;
        };
        let end_piece = *touching.last().unwrap();
        let mut flagged_edges = Vec::new();
        for &idx in &touching {
            let e = view.pieces[idx].edge;
            if !flagged_edges.contains(&e) {
                flagged_edges.push(e);
            }
        }
        let coord = round5_coord(c.coord);
        let kind = HotspotKind::UnsignalizedCrossing;
        out.push(Candidate {
            hotspot: Hotspot {
                ascent: None,
                bbox: [coord[0], coord[1], coord[0], coord[1]],
                coord,
                distance: 0.0,
                duration: 0.0,
                grade_pct: None,
                id: String::new(),
                input_span: [c.input_index, c.input_index],
                kind,
                lanes: c.facts.lanes,
                maxspeed: c.facts.maxspeed,
                rank: 0,
                score,
                severity,
                street: c.street.clone(),
                surface: None,
            },
            group_idx,
            start_piece,
            end_piece,
            flagged_edges,
            crossing_is_turn: c.kind != "cross",
            repair_tier: repair_tier_for(kind, severity),
        });
    }
}

fn default_group_crossings(g: &Graph, m: &Metric, crossing_idx: &CrossingIndex, view: &GroupView) -> Vec<AuditCrossing> {
    let legs: Vec<SummaryLeg<'_>> = view
        .runs
        .iter()
        .map(|run| SummaryLeg {
            g,
            m,
            crossings: crossing_idx,
            route: &run.route,
        })
        .collect();
    summary::route_crossings_legs(&legs)
        .into_iter()
        .map(|c| AuditCrossing {
            input_index: view.input_index(c.index),
            raw_index: c.index,
            coord: c.coord,
            street: c.street,
            light: c.light,
            stop: c.stop.map(String::from),
            kind: c.kind.to_string(),
            level: c.level,
            facts: c.facts,
        })
        .collect()
}

fn collect_candidates(
    g: &Graph,
    match_m: &Metric,
    crossing_idx: &CrossingIndex,
    views: &[GroupView<'_>],
    precomputed_crossings: Option<&[Vec<AuditCrossing>]>,
) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for (gi, view) in views.iter().enumerate() {
        if view.pieces.is_empty() {
            continue;
        }
        detect_unprotected_busy(g, match_m, gi, view, &mut candidates);
        detect_steps(g, match_m, gi, view, &mut candidates);
        detect_rough_surfaces(g, match_m, gi, view, &mut candidates);
        detect_steep_climbs(g, gi, view, &mut candidates);
        let owned;
        let group_crossings = match precomputed_crossings.and_then(|all| all.get(gi)) {
            Some(list) => list.as_slice(),
            None => {
                owned = default_group_crossings(g, match_m, crossing_idx, view);
                &owned
            }
        };
        detect_unsignalized_crossings(gi, view, group_crossings, &mut candidates);
    }
    candidates.sort_by(|a, b| {
        b.hotspot
            .score
            .total_cmp(&a.hotspot.score)
            .then(a.hotspot.severity.cmp(&b.hotspot.severity))
            .then(a.hotspot.input_span[0].cmp(&b.hotspot.input_span[0]))
            .then(a.hotspot.kind.cmp(&b.hotspot.kind))
    });
    for (idx, c) in candidates.iter_mut().enumerate() {
        let rank = (idx + 1) as u32;
        c.hotspot.rank = rank;
        c.hotspot.id = format!("h{rank}");
    }
    candidates
}

/// Audit matched route groups and return ranked `Hotspot`s (without running repair).
pub fn audit_groups(
    g: &Graph,
    match_m: &Metric,
    crossing_idx: &CrossingIndex,
    groups: &[&[Run]],
    n_points: usize,
    precomputed_crossings: Option<&[Vec<AuditCrossing>]>,
    opts: AuditOptions,
) -> Vec<Hotspot> {
    let views: Vec<GroupView<'_>> = groups.iter().map(|runs| GroupView::new(runs, n_points)).collect();
    let mut candidates = collect_candidates(g, match_m, crossing_idx, &views, precomputed_crossings);
    let max_h = opts.max_hotspots.clamp(1, MAX_HOTSPOTS_CAP);
    candidates.truncate(max_h);
    candidates.into_iter().map(|c| c.hotspot).collect()
}

fn steps_meters(g: &Graph, pieces: &[Piece]) -> f64 {
    pieces
        .iter()
        .filter(|p| p.len > 0.0 && g.way_of(p.de).rc() == RoadClass::Steps)
        .map(|p| p.len)
        .sum()
}

fn same_piece(a: &Piece, b: &Piece) -> bool {
    a.de == b.de
        && (a.len - b.len).abs() < 0.5
        && a.pts.first().zip(b.pts.first()).is_some_and(|(&x, &y)| haversine(x, y) < 0.5)
        && a.pts.last().zip(b.pts.last()).is_some_and(|(&x, &y)| haversine(x, y) < 0.5)
}

fn ranges_overlap(a: [usize; 2], b: [usize; 2]) -> bool {
    a[0] <= b[1] && b[0] <= a[1]
}

fn select_anchors(
    repair_m: &Metric,
    view: &GroupView,
    start_piece: usize,
    end_piece: usize,
    min_piece: usize,
    max_piece: usize,
    pad_m: f64,
) -> Option<(usize, usize)> {
    // Walk upstream from start_piece by up to pad_m (at least 1 piece outside
    // the hotspot when available), ensuring anchor edge is usable under repair_m.
    let mut a = start_piece;
    let mut back = 0.0;
    let mut stepped_a = false;
    while a > min_piece && (!stepped_a || back < pad_m) {
        let prev = a - 1;
        if view.pieces[prev].len >= 0.01 {
            back += view.pieces[prev].len;
            stepped_a = true;
        }
        a = prev;
    }
    while a > min_piece && !repair_m.usable(view.pieces[a].de) {
        a -= 1;
    }
    if !repair_m.usable(view.pieces[a].de) {
        // Fallback: try first usable piece forward within the window.
        let found = (a..=max_piece).find(|&i| repair_m.usable(view.pieces[i].de))?;
        a = found;
    }

    let mut b = end_piece;
    let mut fwd = 0.0;
    let mut stepped_b = false;
    while b < max_piece && (!stepped_b || fwd < pad_m) {
        let next = b + 1;
        if view.pieces[next].len >= 0.01 {
            fwd += view.pieces[next].len;
            stepped_b = true;
        }
        b = next;
    }
    while b < max_piece && !repair_m.usable(view.pieces[b].de) {
        b += 1;
    }
    if !repair_m.usable(view.pieces[b].de) {
        let found = (a..=max_piece).rev().find(|&i| repair_m.usable(view.pieces[i].de))?;
        b = found;
    }
    (a <= b).then_some((a, b))
}

fn overlay_for_candidate(view: &GroupView, cand: &Candidate, a_idx: usize, b_idx: usize) -> Overlay {
    let mut edge_len: HashMap<u32, f64> = HashMap::new();
    for &e in &cand.flagged_edges {
        edge_len.entry(e).or_insert(0.0);
    }
    for gp in &view.pieces[cand.start_piece..=cand.end_piece] {
        if let Some(len) = edge_len.get_mut(&gp.edge) {
            *len += gp.len;
        }
    }
    let all_entries: Vec<(u32, f64)> = edge_len.into_iter().collect();
    let keep_unfiltered = cand.hotspot.kind == HotspotKind::UnprotectedBusy || cand.hotspot.kind == HotspotKind::Steps;
    let filtered: Vec<(u32, f64)> = all_entries
        .iter()
        .copied()
        .filter(|&(edge, _)| {
            let is_anchor = a_idx < b_idx && (edge == view.pieces[a_idx].edge || edge == view.pieces[b_idx].edge);
            !is_anchor || keep_unfiltered
        })
        .collect();
    // If every flagged edge is also an anchor edge (e.g. a short 2-edge track
    // crossing a busy street at its middle junction), keep them penalized so the
    // bypass search actually seeks a parallel crossing.
    let chosen = if filtered.is_empty() { all_entries } else { filtered };
    let penalties: Vec<(u32, f32)> = chosen
        .into_iter()
        .map(|(edge, len)| {
            let p = match cand.hotspot.kind {
                HotspotKind::Steps => 1800.0,
                HotspotKind::UnsignalizedCrossing => 240.0,
                HotspotKind::UnprotectedBusy => (len * 2.5).clamp(150.0, 3600.0),
                HotspotKind::SteepClimb => (len * 2.0).clamp(180.0, 3600.0),
                HotspotKind::RoughSurface => (len * 1.5).clamp(120.0, 1800.0),
            };
            (edge, p as f32)
        })
        .collect();
    Overlay::new(penalties)
}

struct GateInput<'a> {
    kind: HotspotKind,
    orig_summary: &'a RouteSummary,
    bypass_summary: &'a RouteSummary,
    orig_anchored: &'a RouteSummary,
    bypass_anchored: &'a RouteSummary,
    orig_steps_m: f64,
    bypass_steps_m: f64,
    extra_duration: f64,
    total_extra_so_far: f64,
    opts: RepairOptions,
}

fn passes_quality_gate(input: &GateInput<'_>) -> bool {
    if input.extra_duration > input.opts.max_fix_extra_duration {
        return false;
    }
    if input.total_extra_so_far + input.extra_duration > input.opts.max_extra_duration {
        return false;
    }
    // Reject introducing new stairs anywhere.
    if input.bypass_steps_m > input.orig_steps_m + 0.1 {
        return false;
    }

    let d_unprot = input.bypass_summary.infra.unprotected_busy.meters - input.orig_summary.infra.unprotected_busy.meters;
    let d_busy_x_anchored = input.bypass_anchored.crossings.busy_unsignalized as i32 - input.orig_anchored.crossings.busy_unsignalized as i32;
    let d_ascent = input.bypass_summary.ascent - input.orig_summary.ascent;

    let improved = match input.kind {
        HotspotKind::UnprotectedBusy => {
            let cut = -d_unprot;
            let orig_unprot = input.orig_summary.infra.unprotected_busy.meters;
            orig_unprot > 0.0 && cut >= 10.0 && (cut >= 100.0 || cut >= 0.30 * orig_unprot)
        }
        HotspotKind::UnsignalizedCrossing => d_busy_x_anchored <= -1,
        HotspotKind::Steps => {
            input.orig_steps_m > 0.0
                && input.bypass_steps_m < input.orig_steps_m
                && (input.orig_steps_m - input.bypass_steps_m >= 0.5 * input.orig_steps_m || input.bypass_steps_m < 1.0)
        }
        HotspotKind::SteepClimb => d_ascent <= -5.0,
        HotspotKind::RoughSurface => false,
    };
    if !improved {
        return false;
    }

    // Net safety check: never swap one hazard for worse hazards.
    if input.kind != HotspotKind::UnprotectedBusy && d_unprot > 25.0 {
        return false;
    }
    // Exiting an unprotected busy arterial onto a quiet parallel street (and
    // rejoining later) can touch the arterial at the two corner junctions; allow
    // at most those two crossings when avoiding at least 100 m of arterial riding,
    // while still reporting the exact crossing delta.
    let max_new_busy_x = if input.kind == HotspotKind::UnprotectedBusy && -d_unprot >= 100.0 {
        2
    } else {
        0
    };
    if input.kind != HotspotKind::UnsignalizedCrossing && d_busy_x_anchored > max_new_busy_x {
        return false;
    }
    if input.kind != HotspotKind::SteepClimb && d_ascent > 30.0 && input.bypass_summary.ascent > input.orig_summary.ascent + 20.0 {
        return false;
    }
    true
}

struct RepairCtx<'a> {
    g: &'a Graph,
    match_m: &'a Metric<'a>,
    repair_m: &'a Metric<'a>,
    crossing_idx: &'a CrossingIndex,
    opts: RepairOptions,
    control: &'a SearchControl,
}

fn try_repair_candidate(
    ctx: &RepairCtx<'_>,
    view: &GroupView,
    cand: &Candidate,
    accepted_ranges: &[[usize; 2]],
    total_extra_so_far: f64,
    search: &mut Search,
    settled_total: &mut usize,
) -> Result<Option<PlannedRepair>, SearchStopped> {
    let (g, match_m, repair_m, crossing_idx, opts, control) = (ctx.g, ctx.match_m, ctx.repair_m, ctx.crossing_idx, ctx.opts, ctx.control);
    if cand.repair_tier >= 3 {
        return Ok(None);
    }
    let hp_range = [cand.start_piece, cand.end_piece];
    if accepted_ranges.iter().any(|&r| ranges_overlap(hp_range, r)) {
        return Ok(None);
    }
    // Bound anchor search strictly outside already-accepted repair spans on this group.
    let min_piece = accepted_ranges.iter().filter(|r| r[1] < cand.start_piece).map(|r| r[1] + 1).max().unwrap_or(0);
    let max_piece = accepted_ranges
        .iter()
        .filter(|r| r[0] > cand.end_piece)
        .map(|r| r[0].saturating_sub(1))
        .min()
        .unwrap_or(view.pieces.len() - 1);
    if min_piece > cand.start_piece || max_piece < cand.end_piece {
        return Ok(None);
    }

    let pads: &[f64] = if cand.repair_tier <= 1 {
        &[ANCHOR_PAD_M, ANCHOR_WIDE_PAD_M]
    } else {
        &[ANCHOR_PAD_M]
    };

    for (attempt, &pad_m) in pads.iter().enumerate() {
        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        let Some((a_idx, b_idx)) = select_anchors(repair_m, view, cand.start_piece, cand.end_piece, min_piece, max_piece, pad_m) else {
            return Ok(None);
        };
        if attempt > 0 && a_idx == min_piece && b_idx == max_piece && pad_m > ANCHOR_PAD_M {
            // Avoid redundant second search when first attempt already reached the group bounds.
            let prev = select_anchors(repair_m, view, cand.start_piece, cand.end_piece, min_piece, max_piece, ANCHOR_PAD_M);
            if prev == Some((a_idx, b_idx)) {
                break;
            }
        }
        let src = view.start_snap(a_idx, g);
        let dst = view.end_snap(b_idx, g);
        let overlay = overlay_for_candidate(view, cand, a_idx, b_idx);
        let repair_overlay_m = repair_m.with_overlay(Arc::new(overlay));

        let remaining_global = control.work.remaining();
        let remaining_cap = control.max_settled.saturating_sub(*settled_total);
        let per_fix_limit = REPAIR_PER_FIX_SETTLED.min(remaining_global).min(remaining_cap);
        if per_fix_limit == 0 {
            return Err(SearchStopped::Exhausted);
        }
        let prev_ctrl = search.control.clone();
        search.control = SearchControl {
            max_settled: per_fix_limit,
            cancelled: control.cancelled.clone(),
            abort: control.abort.clone(),
            work: Arc::new(crate::search::WorkBudget::new(per_fix_limit)),
        };
        let found = search.route(g, &repair_overlay_m, &src, &dst);
        let ran = search.settled;
        let stop_reason = search.stopped;
        search.control = prev_ctrl;

        *settled_total += ran;
        let charge_res = control.work.charge(ran);
        if stop_reason == Some(SearchStopped::Cancelled) || control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }
        charge_res?;
        let Some(found) = found else {
            if stop_reason == Some(SearchStopped::Exhausted) && control.work.exhausted() {
                return Err(SearchStopped::Exhausted);
            }
            continue;
        };

        let anchored_orig = view.slice_route(a_idx, b_idx);
        let anchored_bypass = route::assemble(g, repair_m, &found, &src, &dst);
        if anchored_bypass.pieces.is_empty() {
            continue;
        }
        if anchored_orig.pieces.iter().map(|p| p.de).eq(anchored_bypass.pieces.iter().map(|p| p.de)) {
            continue;
        }

        // Strip zero-length junction stub pieces from bypass before trimming shared ends.
        let mut bp_start = 0usize;
        let mut bp_end = anchored_bypass.pieces.len();
        while bp_start < bp_end && anchored_bypass.pieces[bp_start].len < 0.01 {
            bp_start += 1;
        }
        while bp_end > bp_start && anchored_bypass.pieces[bp_end - 1].len < 0.01 {
            bp_end -= 1;
        }
        if bp_start >= bp_end {
            continue;
        }

        let mut op_start = a_idx;
        let mut op_end = b_idx + 1; // exclusive
        // For turn crossings, avoid trimming across the crossing vertex so the
        // trimmed slice itself includes both sides of the avoided turn.
        let keep_turn_lo = cand.crossing_is_turn.then_some(cand.start_piece);
        let keep_turn_hi = cand.crossing_is_turn.then_some(cand.end_piece + 1);

        while op_start < op_end && bp_start < bp_end {
            if keep_turn_lo.is_some_and(|lo| op_start >= lo) {
                break;
            }
            if same_piece(view.piece(op_start), &anchored_bypass.pieces[bp_start]) {
                op_start += 1;
                bp_start += 1;
            } else {
                break;
            }
        }
        while op_end > op_start && bp_end > bp_start {
            if keep_turn_hi.is_some_and(|hi| op_end <= hi) {
                break;
            }
            if same_piece(view.piece(op_end - 1), &anchored_bypass.pieces[bp_end - 1]) {
                op_end -= 1;
                bp_end -= 1;
            } else {
                break;
            }
        }
        if op_start >= op_end || bp_start >= bp_end {
            continue;
        }

        let orig_trimmed = view.slice_route(op_start, op_end - 1);
        let bypass_trimmed = rebuild_route(anchored_bypass.pieces[bp_start..bp_end].to_vec());
        if orig_trimmed.pieces.iter().map(|p| p.de).eq(bypass_trimmed.pieces.iter().map(|p| p.de)) {
            continue;
        }

        let orig_summary = summary::summarize_route(g, match_m, &orig_trimmed, crossing_idx);
        let bypass_summary = summary::summarize_route(g, repair_m, &bypass_trimmed, crossing_idx);
        let orig_anchored_summary = summary::summarize_route(g, match_m, &anchored_orig, crossing_idx);
        let bypass_anchored_summary = summary::summarize_route(g, repair_m, &anchored_bypass, crossing_idx);
        let orig_steps = steps_meters(g, &orig_trimmed.pieces);
        let bypass_steps = steps_meters(g, &bypass_trimmed.pieces);
        let delta = RepairDelta::between(&orig_summary, &bypass_summary);

        if !passes_quality_gate(&GateInput {
            kind: cand.hotspot.kind,
            orig_summary: &orig_summary,
            bypass_summary: &bypass_summary,
            orig_anchored: &orig_anchored_summary,
            bypass_anchored: &bypass_anchored_summary,
            orig_steps_m: orig_steps,
            bypass_steps_m: bypass_steps,
            extra_duration: delta.duration,
            total_extra_so_far,
            opts,
        }) {
            continue;
        }

        // Ensure the trimmed replacement doesn't overlap any accepted range.
        let replace_piece_range = [op_start, op_end - 1];
        if accepted_ranges.iter().any(|&r| ranges_overlap(replace_piece_range, r)) {
            continue;
        }

        let cf = view.pieces[op_start].coord_from;
        let ct = view.pieces[op_end - 1].coord_to;
        let in_a = view.input_index(cf);
        let in_b = view.input_index(ct).max(in_a);
        let street = if !cand.hotspot.street.is_empty() {
            cand.hotspot.street.clone()
        } else {
            let idxs: Vec<usize> = (op_start..op_end).collect();
            dominant_street(g, view, &idxs)
        };
        return Ok(Some(PlannedRepair {
            hotspot_id: cand.hotspot.id.clone(),
            hotspot_kind: cand.hotspot.kind,
            street,
            replace_span: [in_a, in_b],
            group_idx: cand.group_idx,
            replace_piece_range,
            original_summary: orig_summary,
            bypass_summary,
            delta,
            bypass_route: bypass_trimmed,
        }));
    }
    Ok(None)
}

fn stitch_group(view: &GroupView, repairs: &[&PlannedRepair]) -> Route {
    let mut sorted = repairs.to_vec();
    sorted.sort_by_key(|r| r.replace_piece_range[0]);
    let mut pieces: Vec<Piece> = Vec::new();
    let mut cursor = 0usize;
    for r in sorted {
        let [start, end] = r.replace_piece_range;
        for i in cursor..start {
            pieces.push(view.piece(i).clone());
        }
        pieces.extend(r.bypass_route.pieces.iter().cloned());
        cursor = end + 1;
    }
    for i in cursor..view.pieces.len() {
        pieces.push(view.piece(i).clone());
    }
    rebuild_route(pieces)
}

fn stitch_full_track(points: &[[f64; 2]], views: &[GroupView<'_>], repaired_groups: &[Route]) -> (Vec<[f64; 2]>, Vec<f32>) {
    let mut coords: Vec<[f64; 2]> = Vec::new();
    let mut ele: Vec<f32> = Vec::new();
    let push_pt = |coords: &mut Vec<[f64; 2]>, ele: &mut Vec<f32>, p: [f64; 2], z: f32| {
        if coords.last().is_some_and(|&prev| haversine(prev, p) < 0.05) {
            return;
        }
        coords.push(p);
        ele.push(z);
    };

    if views.is_empty() || points.is_empty() {
        for &p in points {
            push_pt(&mut coords, &mut ele, p, f32::NAN);
        }
        return (coords, ele);
    }

    let mut cursor = 0usize;
    let last = points.len().saturating_sub(1);
    for (view, route) in views.iter().zip(repaired_groups) {
        let g_from = view.runs.first().map_or(0.0, |r| r.from);
        let g_to = view.runs.last().map_or(last as f64, |r| r.to);
        let start_idx = (g_from.floor() as usize).min(last);
        if g_from > cursor as f64 + 1e-6 {
            for &p in &points[cursor..=start_idx] {
                push_pt(&mut coords, &mut ele, p, f32::NAN);
            }
        }
        for (&p, &z) in route.coords.iter().zip(&route.ele) {
            push_pt(&mut coords, &mut ele, p, z);
        }
        cursor = (g_to.ceil() as usize).min(points.len());
    }
    if cursor < points.len() {
        let last_to = views.last().and_then(|v| v.runs.last()).map_or(0.0, |r| r.to);
        if (last as f64) > last_to + 1e-6 {
            for &p in &points[cursor..] {
                push_pt(&mut coords, &mut ele, p, f32::NAN);
            }
        }
    }
    (coords, ele)
}

/// Audit matched route groups and compute local bypass repairs using `repair_m`.
#[allow(clippy::too_many_arguments)]
pub fn audit_and_repair_groups(
    g: &Graph,
    match_m: &Metric,
    repair_m: &Metric,
    crossing_idx: &CrossingIndex,
    groups: &[&[Run]],
    points: &[[f64; 2]],
    precomputed_crossings: Option<&[Vec<AuditCrossing>]>,
    audit_opts: AuditOptions,
    repair_opts: RepairOptions,
    search: &mut Search,
    control: &SearchControl,
) -> Result<AuditAndRepair, SearchStopped> {
    let views: Vec<GroupView<'_>> = groups.iter().map(|runs| GroupView::new(runs, points.len())).collect();
    let all_candidates = collect_candidates(g, match_m, crossing_idx, &views, precomputed_crossings);

    // Build repair ordering: prioritize high-severity unprotected busy / unsignalized crossing / steps.
    let mut repair_order: Vec<usize> = (0..all_candidates.len()).filter(|&i| all_candidates[i].repair_tier < 3).collect();
    repair_order.sort_by(|&a, &b| {
        let (ca, cb) = (&all_candidates[a], &all_candidates[b]);
        ca.repair_tier
            .cmp(&cb.repair_tier)
            .then(cb.hotspot.score.total_cmp(&ca.hotspot.score))
            .then(ca.hotspot.rank.cmp(&cb.hotspot.rank))
    });

    let max_fixes = repair_opts.max_fixes.clamp(1, MAX_FIXES_CAP);
    let mut accepted_by_group: Vec<Vec<[usize; 2]>> = vec![Vec::new(); views.len()];
    let mut repairs: Vec<PlannedRepair> = Vec::new();
    let mut total_extra_duration = 0.0f64;
    let mut settled = 0usize;

    let ctx = RepairCtx {
        g,
        match_m,
        repair_m,
        crossing_idx,
        opts: repair_opts,
        control,
    };
    for idx in repair_order {
        if repairs.len() >= max_fixes {
            break;
        }
        let cand = &all_candidates[idx];
        let view = &views[cand.group_idx];
        if let Some(fix) = try_repair_candidate(&ctx, view, cand, &accepted_by_group[cand.group_idx], total_extra_duration, search, &mut settled)? {
            total_extra_duration += fix.delta.duration;
            accepted_by_group[cand.group_idx].push(fix.replace_piece_range);
            repairs.push(fix);
        }
    }

    // Order emitted repairs by position along the input line.
    repairs.sort_by_key(|r| (r.group_idx, r.replace_piece_range[0]));

    let mut orig_legs_routes: Vec<Route> = Vec::with_capacity(views.len());
    let mut repaired_groups: Vec<Route> = Vec::with_capacity(views.len());
    for (gi, view) in views.iter().enumerate() {
        let orig_group_route = if view.pieces.is_empty() {
            rebuild_route(Vec::new())
        } else {
            view.slice_route(0, view.pieces.len() - 1)
        };
        let group_repairs: Vec<&PlannedRepair> = repairs.iter().filter(|r| r.group_idx == gi).collect();
        let stitched = if group_repairs.is_empty() {
            orig_group_route.clone()
        } else {
            stitch_group(view, &group_repairs)
        };
        orig_legs_routes.push(orig_group_route);
        repaired_groups.push(stitched);
    }

    let orig_legs: Vec<SummaryLeg<'_>> = orig_legs_routes
        .iter()
        .map(|route| SummaryLeg {
            g,
            m: match_m,
            crossings: crossing_idx,
            route,
        })
        .collect();
    let orig_total = summary::summarize_legs(&orig_legs);

    let repaired_summary = if repairs.is_empty() {
        orig_total.clone()
    } else {
        // Compute repaired summary using repair_m on bypass segments and match_m on untouched
        // segments via summing per-segment summary? Wait: summarize_legs needs one metric per leg;
        // using match_m on the stitched route keeps untouched speed/mode identical and reports
        // consistent measured facts (traffic, infra, crossings, surface, ascent, distance).
        let rep_legs: Vec<SummaryLeg<'_>> = repaired_groups
            .iter()
            .map(|route| SummaryLeg {
                g,
                m: match_m,
                crossings: crossing_idx,
                route,
            })
            .collect();
        summary::summarize_legs(&rep_legs)
    };

    let (repaired_coords, repaired_ele) = stitch_full_track(points, &views, &repaired_groups);

    let repair_summary = RepairSummary {
        busy_meters_avoided: tenth((orig_total.traffic.busy.meters - repaired_summary.traffic.busy.meters).max(0.0)),
        fix_count: repairs.len(),
        total_extra_distance: tenth(repaired_summary.distance - orig_total.distance),
        total_extra_duration: tenth(repaired_summary.duration - orig_total.duration),
        unprotected_busy_meters_avoided: tenth((orig_total.infra.unprotected_busy.meters - repaired_summary.infra.unprotected_busy.meters).max(0.0)),
        unsignalized_crossings_avoided: (orig_total.crossings.busy_unsignalized as i32 - repaired_summary.crossings.busy_unsignalized as i32).max(0),
        summary: repaired_summary,
    };

    let max_h = audit_opts.max_hotspots.clamp(1, MAX_HOTSPOTS_CAP);
    let hotspots = all_candidates.into_iter().take(max_h).map(|c| c.hotspot).collect();

    Ok(AuditAndRepair {
        hotspots,
        repairs,
        repair_summary,
        repaired_groups,
        repaired_coords,
        repaired_ele,
        settled,
    })
}

/// Convenience helper for tests and callers that hold a single matched `Run`.
pub fn audit_run(g: &Graph, match_m: &Metric, crossing_idx: &CrossingIndex, run: &Run, n_points: usize, opts: AuditOptions) -> Vec<Hotspot> {
    let group = std::slice::from_ref(run);
    audit_groups(g, match_m, crossing_idx, std::slice::from_ref(&group), n_points, None, opts)
}

/// Keep unused import clean when atomic ordering is only referenced via SearchControl.
#[allow(dead_code)]
fn _check_cancelled(control: &SearchControl) -> bool {
    control.cancelled.load(AtomicOrdering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::matching;
    use crate::test_support::{Network, at};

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

    fn set_ele(g: &mut Graph, node_ele_dm: &[i16]) {
        let mut geom_ele = vec![0i16; g.geom.len()];
        for e in 0..g.n_edges() {
            let lo = g.edge_geom[e] as usize;
            let hi = g.edge_geom[e + 1] as usize;
            let za = node_ele_dm[g.edge_from(e) as usize];
            let zb = node_ele_dm[g.edge_to(e) as usize];
            let span = (hi - lo).saturating_sub(1);
            for (k, slot) in geom_ele[lo..hi].iter_mut().enumerate() {
                if za == i16::MIN || zb == i16::MIN {
                    *slot = i16::MIN;
                } else if span == 0 {
                    *slot = za;
                } else {
                    *slot = za + ((i32::from(zb - za) * k as i32) / span as i32) as i16;
                }
            }
        }
        g.geom_ele = Box::leak(geom_ele.into_boxed_slice());
    }

    /// Network with shared quiet approach/exit trunks, a busy 4-lane arterial
    /// in the middle, and a quiet parallel bike path 50 m north.
    fn busy_parallel_graph() -> Graph {
        // 0 --(Oak 200m)-- 1 --(Busy Blvd 400m)-- 2 --(Oak 200m)-- 3
        //                  \--(North Spur 50m)-- 4 --(Park Path 400m)-- 5 --(South Spur 50m)-- 2
        // Strings: 0="", 1="Oak St", 2="Busy Blvd", 3="Park Path", 4="asphalt"
        let nodes = [
            [0, 0],          // 0
            [20_000, 0],     // 1 (~175 m)
            [60_000, 0],     // 2 (~350 m from 1)
            [80_000, 0],     // 3 (~175 m from 2)
            [20_000, 4_500], // 4 (~50 m north of 1)
            [60_000, 4_500], // 5 (~50 m north of 2)
        ];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        {
            let e = net.edge(1, 2);
            e.way.name = 2;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.lanes = 4;
            e.way.maxspeed_fwd = 65.0;
            e.way.maxspeed_bwd = 65.0;
            e.way.infra = kinds::INFRA_NONE;
            e.way.surface = 4;
        }
        {
            let e = net.edge(2, 3);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        {
            let e = net.edge(1, 4);
            e.way.name = 3;
            e.way.road_class = RoadClass::Residential as u8;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        {
            let e = net.edge(4, 5);
            e.way.name = 3;
            e.way.road_class = RoadClass::Cycleway as u8;
            e.way.level = kinds::QUIET;
            e.way.infra = kinds::INFRA_PATH;
            e.way.surface = 4;
            e.area = graph::AREA_PARK;
        }
        {
            let e = net.edge(5, 2);
            e.way.name = 3;
            e.way.road_class = RoadClass::Residential as u8;
            e.way.level = kinds::QUIET;
            e.way.surface = 4;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Oak St", "Busy Blvd", "Park Path", "asphalt"]);
        g
    }

    fn route_line(g: &Graph, m: &Metric, start_edge: u32, end_edge: u32) -> (Vec<[f64; 2]>, matching::Matched) {
        let src = at(g, start_edge, 0.0);
        let dst = at(g, end_edge, 1.0);
        let found = Search::new(g).route(g, m, &src, &dst).unwrap();
        let r = route::assemble(g, m, &found, &src, &dst);
        let line = r.coords.clone();
        let snapper = snap::Snapper::new(g);
        let matched = matching::match_line(g, m, &snapper, &line, &SearchControl::default(), None).unwrap();
        (line, matched)
    }

    #[test]
    fn detects_unprotected_busy_and_repairs_via_quiet_parallel_path() {
        let g = busy_parallel_graph();
        let idx = CrossingIndex::new(&g);
        let m_direct = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let m_safer = Metric::new(&g, Params::builtin("safer", None).unwrap());

        // Match a line explicitly drawn along Oak St -> Busy Blvd -> Oak St (even when a
        // quiet parallel cycleway exists 50 m north).
        let line: Vec<[f64; 2]> = vec![g.coord(0), g.coord(1), g.coord(2), g.coord(3)];
        let snapper = snap::Snapper::new(&g);
        let matched = matching::match_line(&g, &m_direct, &snapper, &line, &SearchControl::default(), None).unwrap();
        assert_eq!(matched.runs.len(), 1);
        let group: &[Run] = &matched.runs;

        let mut search = Search::new(&g);
        let res = audit_and_repair_groups(
            &g,
            &m_direct,
            &m_safer,
            &idx,
            &[group],
            &line,
            None,
            AuditOptions::default(),
            RepairOptions::default(),
            &mut search,
            &SearchControl::request(),
        )
        .unwrap();

        assert_eq!(res.hotspots.len(), 1, "{:?}", res.hotspots);
        let h = &res.hotspots[0];
        assert_eq!(h.kind, HotspotKind::UnprotectedBusy);
        assert_eq!(h.severity, HotspotSeverity::High);
        assert_eq!(h.street, "Busy Blvd");
        assert_eq!(h.lanes, Some(4));
        assert_eq!(h.maxspeed, Some(65.0));
        assert_eq!(h.rank, 1);
        assert_eq!(h.id, "h1");

        assert_eq!(res.repairs.len(), 1, "expected 1 bypass repair");
        let rep = &res.repairs[0];
        assert_eq!(rep.hotspot_kind, HotspotKind::UnprotectedBusy);
        assert_eq!(rep.street, "Busy Blvd");
        assert!(rep.delta.unprotected_busy_meters < -300.0, "{:?}", rep.delta);
        assert_eq!(rep.bypass_summary.infra.unprotected_busy.meters, 0.0);
        // Untouched Oak St prefix & suffix must be preserved outside replace_span!
        assert!(
            rep.replace_span[0] >= 1 && rep.replace_span[1] <= line.len() - 2,
            "{:?} vs len {}",
            rep.replace_span,
            line.len()
        );
        assert_eq!(res.repair_summary.fix_count, 1);
        assert_eq!(res.repair_summary.summary.infra.unprotected_busy.meters, 0.0);
        assert!(res.repair_summary.total_extra_duration > 0.0);
        assert!(res.repair_summary.busy_meters_avoided > 300.0);
    }

    #[test]
    fn sole_busy_corridor_returns_no_repairs() {
        // Only a single busy arterial edge with no parallel bypass.
        let nodes = [[0, 0], [40_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.lanes = 4;
            e.way.surface = 2;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Sole Bridge", "asphalt"]);
        let idx = CrossingIndex::new(&g);
        let m_safer = Metric::new(&g, Params::builtin("safer", None).unwrap());
        let (line, matched) = route_line(&g, &m_safer, 0, 0);
        let group: &[Run] = &matched.runs;
        let mut search = Search::new(&g);
        let res = audit_and_repair_groups(
            &g,
            &m_safer,
            &m_safer,
            &idx,
            &[group],
            &line,
            None,
            AuditOptions::default(),
            RepairOptions::default(),
            &mut search,
            &SearchControl::request(),
        )
        .unwrap();
        assert_eq!(res.hotspots.len(), 1);
        assert!(res.repairs.is_empty(), "sole corridor must yield no fabricated repairs");
        assert_eq!(res.repair_summary.fix_count, 0);
        assert_eq!(res.repair_summary.total_extra_duration, 0.0);
    }

    #[test]
    fn detects_steps_rough_surface_never_unmapped_and_steep_climb() {
        // 0 --(unmapped quiet 100m)-- 1 --(gravel 100m)-- 2 --(steps 25m)-- 3 --(steep 10% 100m)-- 4
        let nodes = [[0, 0], [11_500, 0], [23_000, 0], [26_000, 0], [37_500, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.surface = 0; // unmapped -> must NEVER be flagged!
        }
        {
            let e = net.edge(1, 2);
            e.way.name = 2;
            e.way.level = kinds::QUIET;
            e.way.surface = 5; // gravel -> rough_surface
        }
        {
            let e = net.edge(2, 3);
            e.way.name = 3;
            e.way.road_class = RoadClass::Steps as u8;
            e.way.flags = graph::W_FOOT;
            e.way.level = kinds::QUIET;
            e.way.surface = 6; // asphalt
        }
        {
            let e = net.edge(3, 4);
            e.way.name = 4;
            e.way.level = kinds::QUIET;
            e.way.surface = 6; // asphalt
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Mystery Ln", "Gravel Way", "Park Stairs", "Hill St", "gravel", "asphalt"]);
        // Node elevations in decimetres: flat until node 3, then +10.0 m over ~100 m (~10% climb).
        set_ele(&mut g, &[1000, 1000, 1000, 1000, 1100]);

        let idx = CrossingIndex::new(&g);
        let m_walk = Metric::new(&g, Params::builtin("walk-chill", None).unwrap());
        let (line, matched) = route_line(&g, &m_walk, 0, 3);
        let hotspots = audit_run(&g, &m_walk, &idx, &matched.runs[0], line.len(), AuditOptions::default());

        assert!(
            hotspots.iter().all(|h| h.street != "Mystery Ln"),
            "unmapped surface must never be flagged as rough: {hotspots:?}"
        );
        let rough = hotspots.iter().find(|h| h.kind == HotspotKind::RoughSurface).expect("rough_surface");
        assert_eq!(rough.surface.as_deref(), Some("gravel"));
        assert_eq!(rough.street, "Gravel Way");

        let steps = hotspots.iter().find(|h| h.kind == HotspotKind::Steps).expect("steps");
        assert_eq!(steps.street, "Park Stairs");
        assert_eq!(steps.severity, HotspotSeverity::Medium); // walk without stepFree

        let climb = hotspots.iter().find(|h| h.kind == HotspotKind::SteepClimb).expect("steep_climb");
        assert_eq!(climb.street, "Hill St");
        assert!(climb.grade_pct.unwrap() >= 7.5, "{climb:?}");
        assert!(climb.ascent.unwrap() >= 9.0, "{climb:?}");
        assert_eq!(climb.severity, HotspotSeverity::Medium); // 10 m over 127.9 m = 7.8% (< 8%)
    }

    #[test]
    fn detects_unsignalized_busy_crossing_and_bypasses_to_signalized_crossing() {
        // West-to-east quiet street crossing a busy 4-lane arterial:
        //   0 --(Maple 100m)-- 1 (unsignalized crossing!) --(Maple 100m)-- 2
        //   and north 60m parallel:
        //   0 --(Side W)-- 3 --(Oak 200m)--> 4 (signalized!) --(Oak)--> 5 --(Side E)-- 2
        // Crossing arterial goes N-S through x=10_000 (node 1 unlit, node 4 lit!).
        let nodes = [
            [0, 0],           // 0
            [11_500, 0],      // 1 (unlit crossing of Grand Ave)
            [23_000, 0],      // 2
            [0, 6_000],       // 3 (~66 m north)
            [11_500, 6_000],  // 4 (signalized crossing of Grand Ave)
            [23_000, 6_000],  // 5
            [11_500, -5_000], // 6 (Grand Ave south)
            [11_500, 11_000], // 7 (Grand Ave north)
        ];
        let mut net = Network::new(&nodes);
        for (a, b, name) in [(0, 1, 1), (1, 2, 1), (0, 3, 3), (3, 4, 4), (4, 5, 4), (5, 2, 3)] {
            let e = net.edge(a, b);
            e.way.name = name;
            e.way.level = kinds::QUIET;
            e.way.surface = 5;
        }
        // Busy 4-lane north-south arterial Grand Ave (name=2).
        for (a, b) in [(6, 1), (1, 4), (4, 7)] {
            let e = net.edge(a, b);
            e.way.name = 2;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.level = kinds::BUSY;
            e.way.lanes = 4;
            e.way.maxspeed_fwd = 60.0;
            e.way.maxspeed_bwd = 60.0;
            e.way.surface = 5;
        }
        // Traffic signal ONLY at node 4!
        net.flags[4] = kinds::N_SIGNALS;
        let mut g = net.build();
        attach_strings(&mut g, &["", "Maple St", "Grand Ave", "Side St", "Oak St", "asphalt"]);
        let idx = CrossingIndex::new(&g);
        let m_direct = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let m_safer = Metric::new(&g, Params::builtin("safer", None).unwrap());

        // Match the direct track along Maple St (through unlit crossing at node 1).
        let (line, matched) = route_line(&g, &m_direct, 0, 1);
        let group: &[Run] = &matched.runs;

        let mut search = Search::new(&g);
        let res = audit_and_repair_groups(
            &g,
            &m_direct,
            &m_safer,
            &idx,
            &[group],
            &line,
            None,
            AuditOptions::default(),
            RepairOptions::default(),
            &mut search,
            &SearchControl::request(),
        )
        .unwrap();

        let x = res
            .hotspots
            .iter()
            .find(|h| h.kind == HotspotKind::UnsignalizedCrossing)
            .expect("expected unsignalized_crossing hotspot");
        assert_eq!(x.street, "Grand Ave");
        assert_eq!(x.severity, HotspotSeverity::High);
        assert_eq!(x.lanes, Some(4));
        assert_eq!(x.maxspeed, Some(60.0));
        assert_eq!(res.repairs.len(), 1, "expected bypass to signalized crossing: {:?}", res.repairs.len());
        assert!(res.repairs[0].delta.unsignalized_busy_crossings <= -1);
        assert_eq!(res.repair_summary.unsignalized_crossings_avoided, 1);
    }

    #[test]
    fn respects_max_extra_duration_budget() {
        let g = busy_parallel_graph();
        let idx = CrossingIndex::new(&g);
        let m_direct = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let m_safer = Metric::new(&g, Params::builtin("safer", None).unwrap());
        let line: Vec<[f64; 2]> = vec![g.coord(0), g.coord(1), g.coord(2), g.coord(3)];
        let snapper = snap::Snapper::new(&g);
        let matched = matching::match_line(&g, &m_direct, &snapper, &line, &SearchControl::default(), None).unwrap();
        let group: &[Run] = &matched.runs;

        let mut search = Search::new(&g);
        let res = audit_and_repair_groups(
            &g,
            &m_direct,
            &m_safer,
            &idx,
            &[group],
            &line,
            None,
            AuditOptions::default(),
            RepairOptions {
                max_fixes: 3,
                max_extra_duration: 1.0,
                max_fix_extra_duration: 1.0,
            },
            &mut search,
            &SearchControl::request(),
        )
        .unwrap();
        assert!(res.repairs.is_empty(), "tight duration budget must reject detour");
    }
}
