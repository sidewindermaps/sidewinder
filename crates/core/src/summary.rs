//! Standardized, deterministic route summaries computed as a pure post-pass
//! over any unpacked route (zero search overhead).
//!
//! All values are strictly measured route facts derived from the graph,
//! route pieces, turn instructions, and crossings — never cost-model scores
//! or prose heuristics.

use crate::cost::{self, Metric};
use crate::crossings::{self, Index as CrossingIndex};
use crate::graph::{self, CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT, CHAR_CHANNEL_NAMES, CHAR_CHANNELS, Graph};
use crate::instructions::{self, CONTINUE_ON_STREET, U_TURN_UNKNOWN};
use crate::kinds::{self, SurfaceKind};
use crate::route::{self, Piece, Route};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Minimum packed 4-bit character nibble (`>= 4/15`) for an edge to count toward
/// `RouteSummary.character` channel meters.
pub const CHAR_SUMMARY_MIN_NIBBLE: u8 = 4;
/// Minimum packed 4-bit character nibble (`>= 5/15`) for an edge to qualify for
/// a named street-character highlight corridor.
pub const CHAR_HIGHLIGHT_MIN_NIBBLE: u8 = 5;
/// Maximum unnamed gap length (metres) bridged within one named highlight corridor.
const HIGHLIGHT_GAP_MAX_M: f64 = 40.0;
/// Minimum contiguous corridor length (metres) to emit a highlight.
const HIGHLIGHT_MIN_LEN_M: f64 = 150.0;
/// Maximum number of character highlights emitted on a route summary.
const MAX_HIGHLIGHTS: usize = 5;

/// A turn across busy traffic is lit when a signal is within this many metres
/// of its junction (matching Safer's `crossing_signal_radius`).
pub const TURN_SIGNAL_RADIUS_M: f32 = 25.0;

/// One leg input for summarization or route comparison.
#[derive(Clone, Copy)]
pub struct SummaryLeg<'a> {
    pub g: &'a Graph,
    pub m: &'a Metric<'a>,
    pub crossings: &'a CrossingIndex,
    pub route: &'a Route,
}

/// A distance breakdown entry in metres and share (`0.0..=1.0`) of total distance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareMetric {
    pub meters: f64,
    pub share: f64,
}

/// Measured traffic stress breakdown (mutually exclusive partition summing to total distance).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSummary {
    pub busy: ShareMetric,
    pub moderate: ShareMetric,
    pub quiet: ShareMetric,
}

/// Measured bike infrastructure breakdown (mutually exclusive partition summing to total distance).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfraSummary {
    pub other: ShareMetric,
    pub painted: ShareMetric,
    pub path: ShareMetric,
    pub protected: ShareMetric,
    pub unprotected_busy: ShareMetric,
}

/// Measured crossing counts by traffic level and signalization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossingSummary {
    pub busy_signalized: u32,
    pub busy_unsignalized: u32,
    pub moderate_signalized: u32,
    pub moderate_unsignalized: u32,
    pub signalized: u32,
    pub total: u32,
    pub unsignalized: u32,
}

/// Measured surface breakdown (mutually exclusive partition summing to total distance).
/// Unmapped OSM `surface=*` tags are reported under `unmapped`, never lumped into `unpaved`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceSummary {
    pub paved: ShareMetric,
    pub unmapped: ShareMetric,
    pub unpaved: ShareMetric,
}

/// Measured exposure along one street-character channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterChannelSummary {
    pub intensity: f64,
    pub meters: f64,
    pub share: f64,
}

/// One named street-character highlight corridor along a route.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterHighlight {
    pub from: usize,
    pub length: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub places: Option<Vec<serde_json::Value>>,
    pub street: String,
    pub themes: Vec<String>,
    pub to: usize,
}

/// Standardized street-character exposure and named highlights for non-car routes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterSummary {
    pub culture: CharacterChannelSummary,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom: BTreeMap<String, CharacterChannelSummary>,
    pub food: CharacterChannelSummary,
    pub highlights: Vec<CharacterHighlight>,
    pub indie: CharacterChannelSummary,
    pub nightlife: CharacterChannelSummary,
    pub vibrant: CharacterChannelSummary,
    pub waterfront: CharacterChannelSummary,
}

/// Standardized measured summary of a route.
///
/// Field ordering follows ASCII camelCase order so direct JSON serialization
/// matches `serde_json::Value` key ordering byte-for-byte.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteSummary {
    pub ascent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<CharacterSummary>,
    pub crossings: CrossingSummary,
    pub descent: f64,
    pub distance: f64,
    pub duration: f64,
    pub infra: InfraSummary,
    pub parks: ShareMetric,
    pub surfaces: SurfaceSummary,
    pub traffic: TrafficSummary,
    pub turns: u32,
}

impl RouteSummary {
    /// Remaps `character.highlights[].from/to` from raw joined coordinate
    /// indices to simplified geometry indices, preserving non-degenerate spans
    /// on straight collinear streets whose interior vertices simplify away.
    pub fn remap_spans(&mut self, at: &[usize]) {
        if at.is_empty() {
            return;
        }
        let last = at.len() - 1;
        if let Some(ch) = self.character.as_mut() {
            for h in &mut ch.highlights {
                let raw_from = h.from.min(last);
                let raw_to = h.to.min(last);
                let from = at[raw_from];
                let mut to = at[raw_to];
                // When a non-degenerate highlight ends on a vertex dropped by
                // simplification (`at[raw_to] == at[raw_to - 1]`), map `to` up
                // to the first kept vertex after `raw_to` so straight-street
                // highlights keep a non-empty `[from, to]` segment without
                // perturbing plain RDP geometry.
                if raw_to > raw_from && raw_to > 0 && at[raw_to] == at[raw_to - 1] {
                    let tail = &at[raw_to + 1..];
                    let off = tail.partition_point(|&v| v <= to);
                    if let Some(&ceil) = tail.get(off) {
                        to = ceil;
                    }
                }
                h.from = from;
                h.to = to.max(from);
            }
        }
    }
}

/// A crossing event detected along a route (geometric crossing or turn across busy traffic),
/// carrying both signalization and crossed-street traffic level.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteCrossing {
    pub index: usize,
    pub coord: [f64; 2],
    pub street: String,
    pub light: bool,
    pub stop: Option<&'static str>,
    pub kind: &'static str,
    pub level: u8,
    pub facts: crossings::Facts,
}

#[inline]
pub(crate) fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
}

#[inline]
pub(crate) fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0
}

#[inline]
pub(crate) fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0 + 0.0
}

/// Normalized built-in character score in `[0.0, 1.0]` for stretch `e`, falling
/// back to binary `AREA_VIBRANT*` for `CH_VIBRANT` when `.char` is absent.
#[inline]
pub(crate) fn edge_char_builtin_score(g: &Graph, e: usize, builtin: usize) -> f64 {
    if g.has_character() {
        f64::from(g.char_builtin_score(e, builtin))
    } else if builtin == CH_VIBRANT {
        if g.area(e) & (graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE) != 0 {
            1.0
        } else {
            0.0
        }
    } else {
        0.0
    }
}

/// Whether stretch `e` counts toward built-in channel `builtin` meters
/// (`nibble >= CHAR_SUMMARY_MIN_NIBBLE`, or `AREA_VIBRANT*` when `.char` is absent).
#[inline]
pub(crate) fn edge_char_builtin_active(g: &Graph, e: usize, builtin: usize) -> bool {
    if g.has_character() {
        g.char_builtin_slot(builtin)
            .is_some_and(|slot| g.char_raw_nibble(e, slot) >= CHAR_SUMMARY_MIN_NIBBLE)
    } else if builtin == CH_VIBRANT {
        g.area(e) & (graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE) != 0
    } else {
        false
    }
}

fn summarize_character(legs: &[SummaryLeg<'_>], total_distance: f64) -> Option<CharacterSummary> {
    if legs.is_empty() || legs[0].m.is_car() {
        return None;
    }
    let any_data = legs.iter().any(|l| l.g.has_character() || !l.g.edge_area.is_empty());
    if !any_data {
        return None;
    }

    let mut builtin_meters = [0.0f64; CHAR_CHANNELS];
    let mut builtin_weighted = [0.0f64; CHAR_CHANNELS];
    let mut custom_acc: BTreeMap<String, (f64, f64)> = BTreeMap::new();

    // Ensure every custom channel present in any traversed `.char` sidecar is represented.
    for leg in legs {
        if let Some(ch) = leg.g.character.as_ref() {
            for meta in ch.channels.iter() {
                if meta.builtin.is_none() {
                    custom_acc.entry(meta.id.clone()).or_insert((0.0, 0.0));
                }
            }
        }
    }

    struct HighlightRun {
        street: String,
        from: usize,
        to: usize,
        length: f64,
        theme_weighted: HashMap<String, f64>,
        peak_score: f64,
    }

    let mut finished: Vec<HighlightRun> = Vec::new();
    let mut cur: Option<HighlightRun> = None;
    let mut gap_len = 0.0f64;
    let mut gap_themes: Vec<(String, f64)> = Vec::new();
    let mut gap_peak = 0.0f64;

    let flush =
        |cur: &mut Option<HighlightRun>, finished: &mut Vec<HighlightRun>, gap_len: &mut f64, gap_themes: &mut Vec<(String, f64)>, gap_peak: &mut f64| {
            if let Some(run) = cur.take()
                && run.length >= HIGHLIGHT_MIN_LEN_M
            {
                finished.push(run);
            }
            *gap_len = 0.0;
            gap_themes.clear();
            *gap_peak = 0.0;
        };

    let mut coord_count = 0usize;
    let mut last_coord: Option<[f64; 2]> = None;

    for leg in legs {
        let (g, r) = (leg.g, leg.route);
        let same_point = last_coord.zip(r.coords.first()).is_some_and(|(a, &b)| a == b);
        if last_coord.is_some() && !same_point {
            // Cross-map snap gap: never bridge highlights across regions.
            flush(&mut cur, &mut finished, &mut gap_len, &mut gap_themes, &mut gap_peak);
        }
        let skip = usize::from(same_point);
        let offset = coord_count.saturating_sub(skip);
        coord_count += r.coords.len().saturating_sub(skip);
        if let Some(&c) = r.coords.last() {
            last_coord = Some(c);
        }

        let char_data = g.character.as_ref();
        for (i, piece) in r.pieces.iter().enumerate() {
            let len = piece.len.max(0.0);
            if len < 0.01 {
                continue;
            }
            let e = (piece.de >> 1) as usize;
            let mut piece_themes: Vec<(String, f64)> = Vec::new();
            let mut piece_peak = 0.0f64;

            if let Some(ch) = char_data {
                if let Some(packed) = g.char_scores_packed(e) {
                    let read_nib = |slot: usize| -> u8 {
                        let byte = packed[slot >> 1];
                        if slot & 1 == 0 { byte & 0x0f } else { byte >> 4 }
                    };
                    for b in 0..CHAR_CHANNELS {
                        if let Some(slot) = ch.builtin_slots[b] {
                            let nib = read_nib(usize::from(slot));
                            if nib >= CHAR_SUMMARY_MIN_NIBBLE {
                                let s = f64::from(nib) / 15.0;
                                builtin_meters[b] += len;
                                builtin_weighted[b] += len * s;
                                if nib >= CHAR_HIGHLIGHT_MIN_NIBBLE {
                                    piece_themes.push((CHAR_CHANNEL_NAMES[b].to_string(), s));
                                    if s > piece_peak {
                                        piece_peak = s;
                                    }
                                }
                            }
                        }
                    }
                    for (slot, meta) in ch.channels.iter().enumerate() {
                        if meta.builtin.is_some() {
                            continue;
                        }
                        let nib = read_nib(slot);
                        if nib >= CHAR_SUMMARY_MIN_NIBBLE {
                            let s = f64::from(nib) / 15.0;
                            let entry = custom_acc.entry(meta.id.clone()).or_insert((0.0, 0.0));
                            entry.0 += len;
                            entry.1 += len * s;
                            if nib >= CHAR_HIGHLIGHT_MIN_NIBBLE {
                                piece_themes.push((meta.id.clone(), s));
                                if s > piece_peak {
                                    piece_peak = s;
                                }
                            }
                        }
                    }
                }
            } else if g.area(e) & (graph::AREA_VIBRANT | graph::AREA_VIBRANT_EXPLORE) != 0 {
                builtin_meters[CH_VIBRANT] += len;
                builtin_weighted[CH_VIBRANT] += len;
                piece_themes.push((CHAR_CHANNEL_NAMES[CH_VIBRANT].to_string(), 1.0));
                piece_peak = 1.0;
            }

            let w = g.way_of(piece.de);
            let name_id = if w.name != 0 {
                w.name
            } else {
                g.path_name(piece.de >> 1).map_or(0, |pn| pn.beside)
            };
            let street = g.name(name_id);
            let a = offset + r.piece_first[i];
            let b = a + piece.pts.len().saturating_sub(1);

            if !street.is_empty() && !piece_themes.is_empty() {
                let can_extend = cur.as_ref().is_some_and(|run| run.street == street && gap_len <= HIGHLIGHT_GAP_MAX_M);
                if can_extend {
                    let run = cur.as_mut().unwrap();
                    run.to = b;
                    run.length += gap_len + len;
                    for (name, w_score) in gap_themes.drain(..) {
                        *run.theme_weighted.entry(name).or_insert(0.0) += w_score;
                    }
                    if gap_peak > run.peak_score {
                        run.peak_score = gap_peak;
                    }
                    gap_len = 0.0;
                    gap_peak = 0.0;
                    for (name, s) in piece_themes {
                        *run.theme_weighted.entry(name).or_insert(0.0) += len * s;
                    }
                    if piece_peak > run.peak_score {
                        run.peak_score = piece_peak;
                    }
                } else {
                    flush(&mut cur, &mut finished, &mut gap_len, &mut gap_themes, &mut gap_peak);
                    let mut tw = HashMap::with_capacity(piece_themes.len());
                    for (name, s) in piece_themes {
                        *tw.entry(name).or_insert(0.0) += len * s;
                    }
                    cur = Some(HighlightRun {
                        street: street.to_string(),
                        from: a,
                        to: b,
                        length: len,
                        theme_weighted: tw,
                        peak_score: piece_peak,
                    });
                }
            } else if street.is_empty() {
                if cur.is_some() && gap_len + len <= HIGHLIGHT_GAP_MAX_M {
                    gap_len += len;
                    for (name, s) in piece_themes {
                        gap_themes.push((name, len * s));
                    }
                    if piece_peak > gap_peak {
                        gap_peak = piece_peak;
                    }
                } else {
                    flush(&mut cur, &mut finished, &mut gap_len, &mut gap_themes, &mut gap_peak);
                }
            } else {
                flush(&mut cur, &mut finished, &mut gap_len, &mut gap_themes, &mut gap_peak);
            }
        }
    }
    flush(&mut cur, &mut finished, &mut gap_len, &mut gap_themes, &mut gap_peak);

    finished.sort_by(|a, b| {
        let sa = a.length * a.peak_score;
        let sb = b.length * b.peak_score;
        sb.total_cmp(&sa).then(a.from.cmp(&b.from))
    });
    finished.truncate(MAX_HIGHLIGHTS);

    let highlights: Vec<CharacterHighlight> = finished
        .into_iter()
        .map(|run| {
            let mut themes: Vec<(String, f64)> = run.theme_weighted.into_iter().collect();
            themes.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            CharacterHighlight {
                from: run.from,
                length: tenth(run.length),
                places: None,
                street: run.street,
                themes: themes.into_iter().map(|(name, _)| name).collect(),
                to: run.to,
            }
        })
        .collect();

    let channel_metric = |raw_m: f64, weighted: f64| -> CharacterChannelSummary {
        let meters = tenth(raw_m).min(total_distance);
        let intensity = if raw_m > 0.0 && meters > 0.0 {
            round2((weighted / raw_m).clamp(0.0, 1.0))
        } else {
            0.0
        };
        CharacterChannelSummary {
            intensity,
            meters,
            share: share_of(meters, total_distance),
        }
    };

    let custom: BTreeMap<String, CharacterChannelSummary> = custom_acc
        .into_iter()
        .map(|(name, (raw_m, weighted))| (name, channel_metric(raw_m, weighted)))
        .collect();

    Some(CharacterSummary {
        culture: channel_metric(builtin_meters[CH_CULTURE], builtin_weighted[CH_CULTURE]),
        custom,
        food: channel_metric(builtin_meters[CH_FOOD], builtin_weighted[CH_FOOD]),
        highlights,
        indie: channel_metric(builtin_meters[CH_INDIE], builtin_weighted[CH_INDIE]),
        nightlife: channel_metric(builtin_meters[CH_NIGHTLIFE], builtin_weighted[CH_NIGHTLIFE]),
        vibrant: channel_metric(builtin_meters[CH_VIBRANT], builtin_weighted[CH_VIBRANT]),
        waterfront: channel_metric(builtin_meters[CH_WATERFRONT], builtin_weighted[CH_WATERFRONT]),
    })
}

#[inline]
pub(crate) fn share_of(meters: f64, total: f64) -> f64 {
    if total > 0.0 { round4((meters / total).clamp(0.0, 1.0)) } else { 0.0 }
}

/// Largest-remainder rounding in decimetres (0.1 m) so mutually exclusive bucket
/// totals sum exactly to `total_dm / 10.0` while keeping zero buckets at `0.0`.
pub(crate) fn partition_tenths<const N: usize>(raw: [f64; N], total_dm: i64) -> [f64; N] {
    if total_dm <= 0 {
        return [0.0; N];
    }
    let mut floors = [0i64; N];
    let mut rems = [0.0f64; N];
    let mut sum_floor = 0i64;
    for i in 0..N {
        let scaled = raw[i].max(0.0) * 10.0;
        let f = scaled.floor() as i64;
        floors[i] = f;
        rems[i] = scaled - f as f64;
        sum_floor += f;
    }
    let diff = total_dm - sum_floor;
    if diff > 0 {
        let mut order: Vec<usize> = (0..N).filter(|&i| raw[i] > 0.0).collect();
        order.sort_by(|&a, &b| rems[b].total_cmp(&rems[a]).then(raw[b].total_cmp(&raw[a])).then(a.cmp(&b)));
        if !order.is_empty() {
            for k in 0..diff as usize {
                floors[order[k % order.len()]] += 1;
            }
        }
    } else if diff < 0 {
        let mut order: Vec<usize> = (0..N).filter(|&i| floors[i] > 0).collect();
        order.sort_by(|&a, &b| rems[a].total_cmp(&rems[b]).then(floors[b].cmp(&floors[a])).then(a.cmp(&b)));
        let mut rem = (-diff) as usize;
        for i in order {
            if rem == 0 {
                break;
            }
            if floors[i] > 0 {
                floors[i] -= 1;
                rem -= 1;
            }
        }
    }
    std::array::from_fn(|i| floors[i] as f64 / 10.0 + 0.0)
}

/// A stretch's traffic level in the answer. On foot, a sidewalk or path
/// beside a busy street (`AREA_BUSY`) is as busy as the street; crosswalks keep
/// their own. Bikes read the way's own level.
#[inline]
pub fn traffic_level(g: &Graph, m: &Metric, de: u32) -> u8 {
    let w = g.way_of(de);
    traffic_level_of(g, m, &w, de)
}

#[inline]
pub fn traffic_level_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> u8 {
    let beside =
        m.p.foot && (w.rc().is_path() || w.has2(graph::W2_SIDEWALK)) && !w.has2(graph::W2_CROSSING) && g.area((de >> 1) as usize) & graph::AREA_BUSY != 0;
    if beside { kinds::BUSY.max(w.level) } else { w.level }
}

/// Classify a piece's infrastructure category:
/// 0 = protected, 1 = path, 2 = painted, 3 = unprotected_busy, 4 = other.
///
/// - On `car` routes, bike infrastructure does not apply and highways are not
///   unprotected bike exposure: every stretch reports under `other` (`4`).
/// - On `walk` routes, pedestrians are not credited with bike-only lanes
///   (`protected`/`painted`), and dedicated sidewalks or off-street paths are
///   never classified as `unprotectedBusy`.
#[inline]
pub(crate) fn infra_bucket(m: &Metric, w: &graph::WayInfo, de: u32, level: u8) -> usize {
    if m.is_car() {
        return 4;
    }
    let inf = w.infra_for(de & 1 == 1);
    if m.p.foot {
        if w.rc().is_path() || inf == kinds::INFRA_PATH {
            return 1;
        }
        if w.has2(graph::W2_SIDEWALK) {
            return 4;
        }
        return if level == kinds::BUSY { 3 } else { 4 };
    }
    match inf {
        kinds::INFRA_PROTECTED => 0,
        kinds::INFRA_PATH => 1,
        kinds::INFRA_PAINT => 2,
        _ if level == kinds::BUSY => 3,
        _ => 4,
    }
}

/// Classify a piece's surface into `Paved`, `Unpaved`, or `Unmapped`.
#[inline]
pub(crate) fn surface_kind_of(g: &Graph, m: &Metric, w: &graph::WayInfo, de: u32) -> SurfaceKind {
    let surface_id = if !m.is_car() && !m.p.foot {
        let way = g.edge_way((de >> 1) as usize);
        g.facility_of(way, w.infra, de)
            .filter(|f| f.surface != 0 && !g.name(f.surface).is_empty())
            .map_or(w.surface, |f| f.surface)
    } else {
        w.surface
    };
    kinds::classify_surface(g.name(surface_id))
}

/// Metres of `piece` inside parks, from the graph's area flags (`AREA_PARK`).
#[inline]
pub(crate) fn park_meters_of_piece(g: &Graph, piece: &Piece) -> f64 {
    if piece.len > 0.0 && g.area((piece.de >> 1) as usize) & graph::AREA_PARK != 0 {
        piece.len
    } else {
        0.0
    }
}

/// Turns across busy traffic along a route (same junction rules as `/v1/route`).
pub fn left_crossings(g: &Graph, r: &Route, index: &CrossingIndex) -> Vec<RouteCrossing> {
    let mut out = Vec::new();
    let mut near: Option<Arc<Vec<u32>>> = None;
    for k in 1..r.pieces.len() {
        let (a, b) = (r.pieces[k - 1].de, r.pieces[k].de);
        let v = g.head(a);
        let lv_in = g.way_of(a).level;
        let lv_out = g.way_of(b).level;
        let delta = cost::angle_delta(g.bearing_in(a), g.bearing_out(b));
        let left_hand = g.way_of(a).has3(graph::W3_LEFT_HAND);
        let mut crossed: Option<(&str, &'static str, u32)> = None;
        if delta.abs() > 30.0 && cost::across_traffic(delta, left_hand) && (lv_in == kinds::BUSY || lv_out == kinds::BUSY) {
            let busy = if lv_out == kinds::BUSY { b } else { a };
            crossed = Some((g.name(g.way_of(busy).name), if left_hand { "right" } else { "left" }, busy));
        }
        if let Some((street, kind, busy)) = crossed {
            let near = near.get_or_insert_with(|| cost::nearby_signals(g, TURN_SIGNAL_RADIUS_M));
            let lit = g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
                || near.get(v as usize / 32).is_some_and(|bits| bits & (1 << (v % 32)) != 0)
                || (r.pieces[k - 1].len > 0.0 && g.way_of(a).has2(graph::W2_CROSSING_SIGNALS))
                || (r.pieces[k].len > 0.0 && g.way_of(b).has2(graph::W2_CROSSING_SIGNALS));
            out.push(RouteCrossing {
                index: r.piece_first[k],
                coord: g.coord(v),
                street: street.to_string(),
                light: lit,
                stop: if lit { None } else { index.stop_at(g, v) },
                kind,
                level: kinds::BUSY,
                facts: crossings::way_facts(g, busy),
            });
        }
    }
    out
}

/// Computes geometric and turn-across-traffic crossings for a sequence of legs,
/// indexed into the legs' raw joined coordinates.
pub fn route_crossings_legs(legs: &[SummaryLeg<'_>]) -> Vec<RouteCrossing> {
    if legs.is_empty() || legs[0].m.is_car() {
        return Vec::new();
    }
    let mut line: Vec<[f64; 2]> = Vec::new();
    let mut last_raw: Option<[f64; 2]> = None;
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(legs.len());
    let mut signal_spans: Vec<Vec<(f64, f64)>> = Vec::with_capacity(legs.len());
    let mut out = Vec::new();

    for leg in legs {
        let (g, r) = (leg.g, leg.route);
        let same_point = last_raw.zip(r.coords.first()).is_some_and(|(a, &b)| a == b);
        let skip = usize::from(same_point);
        let offset = line.len().saturating_sub(skip);
        line.extend(r.coords.iter().skip(skip).map(|c| [(c[0] * 1e5).round() / 1e5, (c[1] * 1e5).round() / 1e5]));
        if let Some(&last) = r.coords.last() {
            last_raw = Some(last);
        }

        let mut leg_sigs = Vec::new();
        let mut cur: Option<(usize, usize)> = None;
        for (i, piece) in r.pieces.iter().enumerate() {
            let a = r.piece_first[i];
            let b = a + piece.pts.len().saturating_sub(1);
            let sig = piece.len > 0.0 && g.way_has2_of(piece.de, graph::W2_CROSSING_SIGNALS);
            if sig {
                match cur {
                    Some((_, ref mut end)) if *end == a => *end = b,
                    Some((sa, sb)) => {
                        if sa < sb {
                            leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
                        }
                        cur = Some((a, b));
                    }
                    None => cur = Some((a, b)),
                }
            } else if let Some((sa, sb)) = cur.take()
                && sa < sb
            {
                leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
            }
        }
        if let Some((sa, sb)) = cur
            && sa < sb
        {
            leg_sigs.push(((sa + offset) as f64, (sb + offset) as f64));
        }
        signal_spans.push(leg_sigs);

        out.extend(left_crossings(g, r, leg.crossings).into_iter().map(|mut c| {
            c.index += offset;
            c
        }));
        spans.push((offset, line.len().saturating_sub(1)));
    }

    let mut k = 0;
    while k < legs.len() {
        let mut end = k;
        while end + 1 < legs.len() && std::ptr::eq(legs[end + 1].g, legs[k].g) {
            end += 1;
        }
        let (a, b) = (spans[k].0, spans[end].1);
        if b < line.len() && a <= b {
            let signals: Vec<(f64, f64)> = signal_spans[k..=end].iter().flatten().map(|&(s, e)| (s - a as f64, e - a as f64)).collect();
            out.extend(
                legs[k]
                    .crossings
                    .crossings_on(legs[k].g, &line[a..=b], &signals)
                    .into_iter()
                    .map(|c| RouteCrossing {
                        index: c.index + a,
                        coord: c.coord,
                        street: c.street,
                        light: c.light,
                        stop: c.stop,
                        kind: "cross",
                        level: c.level,
                        facts: c.facts,
                    }),
            );
        }
        k = end + 1;
    }
    out.sort_by_key(|c| c.index);
    out
}

/// Builds a `CrossingSummary` from `(light, traffic_level)` pairs.
pub fn crossing_summary_from(items: impl IntoIterator<Item = (bool, u8)>) -> CrossingSummary {
    let mut s = CrossingSummary::default();
    for (light, level) in items {
        if level == kinds::MODERATE {
            if light {
                s.moderate_signalized += 1;
            } else {
                s.moderate_unsignalized += 1;
            }
        } else if light {
            s.busy_signalized += 1;
        } else {
            s.busy_unsignalized += 1;
        }
    }
    s.signalized = s.busy_signalized + s.moderate_signalized;
    s.unsignalized = s.busy_unsignalized + s.moderate_unsignalized;
    s.total = s.signalized + s.unsignalized;
    s
}

/// Counts significant turns across legs using the same instruction rules as `/v1/route`.
pub fn turn_count_legs(legs: &[SummaryLeg<'_>]) -> u32 {
    let mut turns = 0u32;
    for (li, leg) in legs.iter().enumerate() {
        let mut ins = instructions::instructions(leg.g, leg.m, leg.route);
        let back = li > 0
            && std::ptr::eq(legs[li - 1].g, leg.g)
            && route::told_ends(legs[li - 1].route)
                .zip(route::told_ends(leg.route))
                .is_some_and(|((_, p), (q, _))| p.de ^ 1 == q.de);
        if back && !ins.is_empty() && ins[0].sign == CONTINUE_ON_STREET {
            ins[0].sign = U_TURN_UNKNOWN;
        }
        for step in &ins {
            if step.sign == instructions::FINISH && li + 1 < legs.len() {
                continue;
            }
            if instructions::is_turn(step.sign) {
                turns += 1;
            }
        }
    }
    turns
}

/// Summarize a single-leg route on `g` under metric `m`.
pub fn summarize_route(g: &Graph, m: &Metric, route: &Route, crossings: &CrossingIndex) -> RouteSummary {
    let leg = SummaryLeg { g, m, crossings, route };
    summarize_legs(std::slice::from_ref(&leg))
}

/// Summarize one or more route legs.
pub fn summarize_legs(legs: &[SummaryLeg<'_>]) -> RouteSummary {
    summarize_legs_with_overrides(legs, 0.0, 0.0, None, None)
}

/// Summarize one or more route legs, optionally reusing precomputed turn counts
/// and crossing summaries (and accounting for any cross-map snap gap).
pub fn summarize_legs_with_overrides(
    legs: &[SummaryLeg<'_>],
    gap_meters: f64,
    gap_seconds: f64,
    turns_override: Option<u32>,
    crossings_override: Option<CrossingSummary>,
) -> RouteSummary {
    let mut raw_distance = gap_meters.max(0.0);
    let mut raw_duration = gap_seconds.max(0.0);
    let mut raw_ascent = 0.0f64;
    let mut raw_descent = 0.0f64;
    // Cross-map snap gaps (<=50 m walking connector) count as quiet/other/unmapped
    // so partition sums match total distance even across regional seams.
    let mut traffic_raw = [gap_meters.max(0.0), 0.0, 0.0]; // quiet, moderate, busy
    let mut infra_raw = [0.0, 0.0, 0.0, 0.0, gap_meters.max(0.0)]; // protected, path, painted, unprotected_busy, other
    let mut surface_raw = [0.0, 0.0, gap_meters.max(0.0)]; // paved, unpaved, unmapped
    let mut park_raw = 0.0f64;

    for leg in legs {
        let (g, m, r) = (leg.g, leg.m, leg.route);
        raw_duration += r.time;
        raw_ascent += r.ascent;
        raw_descent += r.descent;
        for piece in &r.pieces {
            let len = piece.len.max(0.0);
            if len == 0.0 {
                continue;
            }
            raw_distance += len;
            let w = g.way_of(piece.de);
            let lv = traffic_level_of(g, m, &w, piece.de);
            match lv {
                kinds::BUSY => traffic_raw[2] += len,
                kinds::MODERATE => traffic_raw[1] += len,
                _ => traffic_raw[0] += len,
            }
            infra_raw[infra_bucket(m, &w, piece.de, lv)] += len;
            match surface_kind_of(g, m, &w, piece.de) {
                SurfaceKind::Paved => surface_raw[0] += len,
                SurfaceKind::Unpaved => surface_raw[1] += len,
                SurfaceKind::Unmapped => surface_raw[2] += len,
            }
            park_raw += park_meters_of_piece(g, piece);
        }
    }

    let total_dm = (raw_distance * 10.0).round() as i64;
    let distance = total_dm as f64 / 10.0 + 0.0;
    let duration = tenth(raw_duration);
    let ascent = tenth(raw_ascent);
    let descent = tenth(raw_descent);

    let [quiet_m, moderate_m, busy_m] = partition_tenths(traffic_raw, total_dm);
    let [protected_m, path_m, painted_m, unprotected_busy_m, other_m] = partition_tenths(infra_raw, total_dm);
    let [paved_m, unpaved_m, unmapped_m] = partition_tenths(surface_raw, total_dm);
    let parks_m = tenth(park_raw.min(raw_distance)).min(distance);

    let metric = |meters: f64| ShareMetric {
        meters,
        share: share_of(meters, distance),
    };

    let turns = turns_override.unwrap_or_else(|| turn_count_legs(legs));
    let crossings = crossings_override.unwrap_or_else(|| {
        let found = route_crossings_legs(legs);
        crossing_summary_from(found.into_iter().map(|c| (c.light, c.level)))
    });

    let character = summarize_character(legs, distance);

    RouteSummary {
        ascent,
        character,
        crossings,
        descent,
        distance,
        duration,
        infra: InfraSummary {
            other: metric(other_m),
            painted: metric(painted_m),
            path: metric(path_m),
            protected: metric(protected_m),
            unprotected_busy: metric(unprotected_busy_m),
        },
        parks: metric(parks_m),
        surfaces: SurfaceSummary {
            paved: metric(paved_m),
            unmapped: metric(unmapped_m),
            unpaved: metric(unpaved_m),
        },
        traffic: TrafficSummary {
            busy: metric(busy_m),
            moderate: metric(moderate_m),
            quiet: metric(quiet_m),
        },
        turns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Params;
    use crate::search::Search;
    use crate::test_support::{Network, at};

    #[test]
    fn surface_classification_keeps_unmapped_distinct_from_unpaved() {
        assert_eq!(kinds::classify_surface(""), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("   "), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("unknown"), SurfaceKind::Unmapped);
        assert_eq!(kinds::classify_surface("yes"), SurfaceKind::Unmapped);

        for s in [
            "paved",
            "asphalt",
            "Asphalt",
            "ASPHALT",
            "concrete",
            "Concrete:Plates",
            "chipseal",
            "paving_stones",
            "cobblestone",
            "wood",
        ] {
            assert_eq!(kinds::classify_surface(s), SurfaceKind::Paved, "{s}");
        }
        for s in [
            "unpaved",
            "UNPAVED",
            "gravel",
            "Gravel",
            "Fine_Gravel",
            "compacted",
            "dirt",
            "ground",
            "sand",
            "grass",
        ] {
            assert_eq!(kinds::classify_surface(s), SurfaceKind::Unpaved, "{s}");
        }
    }

    #[test]
    fn car_and_walk_sidewalk_infra_classification_never_misreports_unprotected_busy() {
        // Walk along a dedicated sidewalk beside a busy road (`AREA_BUSY` + `W2_SIDEWALK`):
        // traffic reports `busy` (beside busy street), but infra does NOT report `unprotectedBusy`.
        let nodes = [[0, 0], [50_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.road_class = kinds::RoadClass::Footway as u8;
            e.way.flags = graph::W_FOOT;
            e.way.flags2 = graph::W2_SIDEWALK;
            e.way.level = kinds::QUIET;
            e.area = graph::AREA_BUSY;
        }
        let g = net.build();
        let idx = CrossingIndex::new(&g);
        let m_walk = Metric::new(&g, Params::builtin("walk-chill", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 0, 1.0);
        let found = Search::new(&g).route(&g, &m_walk, &src, &dst).unwrap();
        let r = route::assemble(&g, &m_walk, &found, &src, &dst);
        let s = summarize_route(&g, &m_walk, &r, &idx);
        assert!(s.traffic.busy.meters > 400.0, "sidewalk beside busy street reports busy traffic: {s:?}");
        assert_eq!(s.infra.unprotected_busy.meters, 0.0, "dedicated sidewalk must not be unprotectedBusy: {s:?}");
        assert!(s.infra.path.meters > 400.0, "footway sidewalk reports under path: {s:?}");
    }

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

    #[test]
    fn summary_invariants_hold_on_synthetic_route() {
        // Nodes 0..=4 form the main route; nodes 5, 6 are side-street stubs at junctions 2 and 3
        // so GraphHopper instruction rules emit real turns at both 90-degree corners.
        let nodes = [
            [0, 0],
            [50_000, 0],
            [100_000, 0],
            [100_000, 50_000],
            [150_000, 50_000],
            [150_000, 0],
            [100_000, 100_000],
        ];
        let mut net = Network::new(&nodes);
        // String ids: 0="", 1="asphalt", 2="gravel", 3="paved", 4="Oak St", 5="Grand Ave", 6="Park Trail", 7="Greenway"
        // Edge 0: quiet residential, unmapped surface ("").
        {
            let e = net.edge(0, 1);
            e.way.name = 4;
            e.way.level = kinds::QUIET;
            e.way.road_class = kinds::RoadClass::Residential as u8;
            e.way.surface = 0;
        }
        // Edge 1: busy primary with protected bike lane, asphalt surface.
        {
            let e = net.edge(1, 2);
            e.way.name = 5;
            e.way.level = kinds::BUSY;
            e.way.road_class = kinds::RoadClass::Primary as u8;
            e.way.infra = kinds::INFRA_PROTECTED;
            e.way.surface = 1;
        }
        // Edge 2: busy secondary, no bike infra, gravel surface, inside park.
        {
            let e = net.edge(2, 3);
            e.way.name = 6;
            e.way.level = kinds::BUSY;
            e.way.road_class = kinds::RoadClass::Secondary as u8;
            e.way.infra = kinds::INFRA_NONE;
            e.way.surface = 2;
            e.area = graph::AREA_PARK;
        }
        // Edge 3: quiet cycleway path, paved surface, inside park.
        {
            let e = net.edge(3, 4);
            e.way.name = 7;
            e.way.level = kinds::QUIET;
            e.way.road_class = kinds::RoadClass::Cycleway as u8;
            e.way.infra = kinds::INFRA_PATH;
            e.way.surface = 3;
            e.area = graph::AREA_PARK;
        }
        // Side-street stubs at nodes 2 and 3.
        net.edge(2, 5).way.name = 5;
        net.edge(3, 6).way.name = 6;
        let mut g = net.build();
        attach_strings(&mut g, &["", "asphalt", "gravel", "paved", "Oak St", "Grand Ave", "Park Trail", "Greenway"]);

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 3, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let route = route::assemble(&g, &m, &found, &src, &dst);
        let idx = CrossingIndex::new(&g);
        let s = summarize_route(&g, &m, &route, &idx);

        // Partition sums equal total distance exactly.
        let traffic_sum = s.traffic.quiet.meters + s.traffic.moderate.meters + s.traffic.busy.meters;
        assert!((traffic_sum - s.distance).abs() < 1e-9, "traffic {traffic_sum} != {}", s.distance);
        let infra_sum = s.infra.protected.meters + s.infra.path.meters + s.infra.painted.meters + s.infra.unprotected_busy.meters + s.infra.other.meters;
        assert!((infra_sum - s.distance).abs() < 1e-9, "infra {infra_sum} != {}", s.distance);
        let surf_sum = s.surfaces.paved.meters + s.surfaces.unpaved.meters + s.surfaces.unmapped.meters;
        assert!((surf_sum - s.distance).abs() < 1e-9, "surfaces {surf_sum} != {}", s.distance);

        // Unmapped stays unmapped, gravel stays unpaved, asphalt+paved stay paved.
        assert!(s.surfaces.unmapped.meters > 400.0, "unmapped: {:?}", s.surfaces);
        assert!(s.surfaces.unpaved.meters > 400.0, "unpaved: {:?}", s.surfaces);
        assert!(s.surfaces.paved.meters > 800.0, "paved: {:?}", s.surfaces);

        // Protected, path, unprotected_busy, and other all populated cleanly.
        assert!(s.infra.protected.meters > 400.0);
        assert!(s.infra.path.meters > 400.0);
        assert!(s.infra.unprotected_busy.meters > 400.0);
        assert!(s.infra.other.meters > 400.0);

        // Parks cover edges 2 and 3.
        assert!(s.parks.meters > 800.0 && s.parks.share > 0.4 && s.parks.share < 0.6);
        // Two 90-degree turns (at node 2 and node 3).
        assert_eq!(s.turns, 2);
        // Crossing summary invariants.
        assert_eq!(s.crossings.signalized, s.crossings.busy_signalized + s.crossings.moderate_signalized);
        assert_eq!(s.crossings.unsignalized, s.crossings.busy_unsignalized + s.crossings.moderate_unsignalized);
        assert_eq!(s.crossings.total, s.crossings.signalized + s.crossings.unsignalized);
    }

    #[test]
    fn character_summary_highlights_gap_bridging_min_len_top_5_and_remap() {
        use crate::test_support::attach_character;

        // Build a straight chain of edges along x (1e-5 deg lng at eq ≈ 1.113 m -> 100 m ≈ 898 micro-deg -> 9000 in 1e7? Wait: 1e7 scale: 1 deg = 1e7, 100 m ≈ 9000).
        // At lat 0: 1000 units (1e-4 deg) ≈ 11.132 m.
        // So: 90 m ≈ 8100, 30 m ≈ 2700, 50 m ≈ 4500, 200 m ≈ 18_000.
        let mut xs = vec![0i32];
        let mut push_len = |dx: i32| {
            let next = *xs.last().unwrap() + dx;
            xs.push(next);
        };
        // Edge 0 (90m) "Grand Blvd" active, Edge 1 (30m) unnamed gap <= 40m, Edge 2 (90m) "Grand Blvd" active -> merges to ~210m highlight!
        push_len(8100);
        push_len(2700);
        push_len(8100);
        // Edge 3 (90m) "Split Ave" active, Edge 4 (50m) unnamed gap > 40m, Edge 5 (90m) "Split Ave" active -> NOT merged, each < 150m -> dropped!
        push_len(8100);
        push_len(4500);
        push_len(8100);
        // Edge 6 (200m) "Low Nibble St" nibble=4 -> counted in meters/intensity, NOT highlight!
        push_len(18_000);
        // Edges 7..12: 6 distinct qualifying highlight streets (200..250m) to verify top-5 cap & ranking!
        for k in 0..6 {
            push_len(18_000 + k * 900);
        }

        let nodes: Vec<[i32; 2]> = xs.iter().map(|&x| [x, 0]).collect();
        let mut net = Network::new(&nodes);
        let edge_names: [u32; 13] = [1, 0, 1, 2, 0, 2, 3, 4, 5, 6, 7, 8, 9];
        for (i, &name) in edge_names.iter().enumerate() {
            let e = net.edge(i as u32, (i + 1) as u32);
            e.way.name = name;
        }
        let mut g = net.build();
        attach_strings(
            &mut g,
            &[
                "",
                "Grand Blvd",
                "Split Ave",
                "Low Nibble St",
                "Street A",
                "Street B",
                "Street C",
                "Street D",
                "Street E",
                "Street F",
            ],
        );
        // Channels: [vibrant, indie, nightlife, food, culture, waterfront, street_art]
        attach_character(
            &mut g,
            &["vibrant", "indie", "nightlife", "food", "culture", "waterfront", "street_art"],
            &[
                (0, &[10, 0, 15, 8, 0, 0, 12]),
                (2, &[10, 0, 15, 8, 0, 0, 12]),
                (3, &[12, 0, 0, 0, 0, 0, 0]),
                (5, &[12, 0, 0, 0, 0, 0, 0]),
                (6, &[4, 3, 0, 0, 0, 0, 0]), // vibrant=4 counted in meters (not highlight); indie=3 ignored completely
                (7, &[6, 0, 0, 0, 0, 0, 0]),
                (8, &[8, 0, 0, 0, 0, 0, 0]),
                (9, &[10, 0, 0, 0, 0, 0, 0]),
                (10, &[12, 0, 0, 0, 0, 0, 0]),
                (11, &[14, 0, 0, 0, 0, 0, 0]),
                (12, &[15, 0, 0, 0, 0, 0, 15]),
            ],
        );

        let m = Metric::new(&g, Params::builtin("direct", None).unwrap());
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 12, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let route = route::assemble(&g, &m, &found, &src, &dst);
        let idx = CrossingIndex::new(&g);
        let mut s = summarize_route(&g, &m, &route, &idx);

        let ch = s.character.as_ref().expect("character summary present");
        // Edge 6 had indie=3 (< 4), so indie meters must be 0.0 and intensity 0.0.
        assert_eq!(ch.indie.meters, 0.0);
        assert_eq!(ch.indie.intensity, 0.0);
        // Custom channel `street_art` present in `custom`.
        assert!(ch.custom.contains_key("street_art"));
        assert!(ch.custom["street_art"].meters > 400.0);

        // Highlights: capped at 5, must NOT include "Split Ave" or "Low Nibble St",
        // MUST include "Grand Blvd" (gap bridged) with themes ordered nightlife > street_art > vibrant > food!
        assert_eq!(ch.highlights.len(), 5, "{:?}", ch.highlights);
        assert!(ch.highlights.iter().all(|h| h.street != "Split Ave" && h.street != "Low Nibble St"));
        assert_eq!(ch.highlights[0].street, "Street F", "highest length*peak_score first: {:?}", ch.highlights);
        let grand = ch.highlights.iter().find(|h| h.street == "Grand Blvd").expect("Grand Blvd merged");
        assert!(grand.length >= 200.0 && grand.length <= 220.0, "grand len={}", grand.length);
        assert_eq!(grand.themes, vec!["nightlife", "street_art", "vibrant", "food"]);

        // Test remap_spans.
        let at_map: Vec<usize> = (0..route.coords.len()).map(|i| i * 2).collect();
        let orig_from = ch.highlights[0].from;
        let orig_to = ch.highlights[0].to;
        s.remap_spans(&at_map);
        assert_eq!(s.character.as_ref().unwrap().highlights[0].from, orig_from * 2);
        assert_eq!(s.character.as_ref().unwrap().highlights[0].to, orig_to * 2);

        // Straight collinear street: RDP drops interior vertices so `at = [0, 0, ..., 0, 1]`.
        // Interior highlight spanning raw `3..=7` must remap to `[0, 1]` instead of `[0, 0]`.
        let mut s_collinear = s.clone();
        let h0 = &mut s_collinear.character.as_mut().unwrap().highlights[0];
        h0.from = 3;
        h0.to = 7;
        let mut collinear_at = vec![0usize; 11];
        collinear_at[10] = 1;
        s_collinear.remap_spans(&collinear_at);
        let remapped = &s_collinear.character.as_ref().unwrap().highlights[0];
        assert_eq!((remapped.from, remapped.to), (0, 1), "straight-street highlight must not collapse");
    }
}
