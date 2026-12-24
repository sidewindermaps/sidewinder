//! Street-snapped, 1D-network-smoothed street character builder (`SWCHAR01`).
//!
//! Produces both the sparse `<graph>.char` routing sidecar and per-channel
//! `(edge, intensity_step, local_step, routing_nibble)` tables so routing and
//! visual Pulse tiles share one street-level truth.

pub mod custom;
pub mod osm;
pub mod smooth;
pub mod snap;
#[cfg(test)]
mod tests;
pub mod waterfront;

pub use custom::{parse_from_arg, read_custom_geojson, read_custom_geojson_str, read_custom_geojson_str_with_archetypes, read_custom_geojson_with_archetypes};
pub use osm::{OsmCharacterExtract, OsmPoiTags, classify_osm_poi, extract_from_pbf, extract_from_pbf_for_graph, is_late_night_hours, parse_opening_hours_tod};
pub use smooth::{blend_routing_nibble, intensity_of_ratio, intensity_step, local_of, local_step};
pub use snap::{BarrierIndex, StreetNameTable, is_character_edge, normalize_street_name};
pub use waterfront::{WaterFeatures, WaterFilter, WaterPolygon, WaterSegment, score_waterfront};

use anyhow::{Result, ensure};
use rayon::prelude::*;
use sidewinder_core::graph::{
    CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT, CHAR_CHANNELS, ChannelMeta, CharacterPayload, Graph, MAX_CHAR_CHANNELS,
    build_rank_dir, validate_channels,
};
use sidewinder_core::snap::Snapper;
use smooth::SnappedContrib;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Emits a concise stderr line with current peak RSS when `SIDEWINDER_CHAR_TRACE`
/// is set (zero cost in normal runs; used to profile continental memory peaks).
#[inline]
pub(crate) fn trace_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SIDEWINDER_CHAR_TRACE").is_some_and(|v| !v.is_empty() && v != "0"))
}

#[inline]
pub(crate) fn trace_mem(stage: &str, detail: impl std::fmt::Display) {
    if trace_enabled() {
        eprintln!(
            "character-trace: {stage}: {detail} (peak RSS {:.1} MB)",
            sidewinder_core::memory::peak_rss_bytes() as f64 / 1e6
        );
    }
}

/// Strength tier of a character contribution, used by 1D neighborhood gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    Hallmark,
    Strong,
    Supporting,
}

/// One classified place/feature contribution ready to snap onto the street network.
#[derive(Clone, Debug)]
pub struct CharacterPoint {
    pub lng: f64,
    pub lat: f64,
    pub street: Option<String>,
    /// Optional building/site outline rings in `[lng, lat]` degrees.
    pub outline: Option<Vec<Vec<[f64; 2]>>>,
    /// Target channel slot index (`0..specs.len()`).
    pub channel: u8,
    /// Archetype bucket ID (`0..64`) for per-edge capping and diversity gating.
    pub archetype: u8,
    /// Contribution weight before capping.
    pub weight: f32,
    /// Per-50m-segment archetype cap (`f32::INFINITY` when uncapped).
    pub cap: f32,
    pub tier: Tier,
    pub chain: bool,
    /// Optional per-period activity weights `[morning (06–11), day (11–17), evening (17–22), late (22–04)]`
    /// in `[0.0, 1.0]`. When `None`, conservative category priors are applied by channel/archetype.
    pub tod_weights: Option<[f32; 4]>,
}

/// Conservative time-of-day activity priors `[morning, day, evening, late]`
/// in `[0.0, 1.0]` when a [`CharacterPoint`] has `tod_weights: None`.
pub fn default_tod_weights(builtin: Option<u8>, archetype: u8) -> [f32; 4] {
    match builtin.map(usize::from) {
        Some(CH_NIGHTLIFE) => [0.05, 0.25, 0.85, 1.0],
        Some(CH_FOOD) => match archetype {
            // Cafe / roastery / coffee / tea / bakery / pastry / ice cream
            1 | 2 => [0.95, 0.85, 0.25, 0.05],
            // Pub / biergarten / brewery
            4 => [0.10, 0.45, 0.95, 0.85],
            // Dining / restaurants / markets / delis / fast food
            _ => [0.20, 0.85, 0.95, 0.25],
        },
        Some(CH_INDIE) => match archetype {
            // Music venue / live music / brewery
            5 | 6 | 11 => [0.10, 0.35, 0.90, 0.95],
            // Roastery / coffee
            8 => [0.95, 0.85, 0.25, 0.05],
            _ => [0.25, 0.95, 0.65, 0.15],
        },
        Some(CH_VIBRANT) => [0.25, 0.95, 0.65, 0.15],
        Some(CH_CULTURE) => match archetype {
            // Theatre / arts centre / concert hall
            2 => [0.20, 0.70, 0.95, 0.25],
            _ => [0.35, 0.95, 0.35, 0.05],
        },
        Some(CH_WATERFRONT) => [0.0, 0.0, 0.0, 0.0],
        // Self-hoster custom channels default to neutral all-day activity unless explicit hours are given.
        _ => [1.0, 1.0, 1.0, 1.0],
    }
}

/// Calibration threshold and 1D neighborhood quality/diversity gate for one channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelGate {
    /// Global threshold `min` for the two-stage log intensity curve.
    pub min_threshold: f64,
    /// Minimum smoothed `Tier::Hallmark` weight in the 1D neighborhood.
    pub min_hallmark: f64,
    /// Minimum smoothed `Hallmark + Strong` weight in the 1D neighborhood.
    pub min_strong_plus: f64,
    /// Minimum number of distinct archetypes present in the 1D neighborhood.
    pub min_archetypes: u32,
    /// Minimum smoothed non-chain weight in the 1D neighborhood.
    pub min_non_chain: f64,
    /// Maximum chain weight allowed per 50 m edge segment (`0.0` excludes chains, `f32::INFINITY` uncapped).
    pub max_chain_per_segment: f32,
}

/// Specification of one output channel in a character build.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelSpec {
    pub id: String,
    pub builtin: Option<u8>,
    pub gate: ChannelGate,
    pub use_local_blend: bool,
}

impl ChannelSpec {
    pub fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            id: self.id.clone(),
            builtin: self.builtin,
        }
    }
}

/// Built-in default specification for canonical channel index `0..CHAR_CHANNELS`.
///
/// Thresholds and gates are calibrated for the street-snapped 120 m 1D triangular
/// smoothing kernel (~0.45x the raw sum of a flat 300 m x 300 m box), so a lone
/// isolated venue or chain strip mall stays zero while real multi-venue urban
/// corridors reach 0.6-0.95 normalized intensity.
pub fn builtin_channel_spec(builtin_idx: usize) -> ChannelSpec {
    match builtin_idx {
        CH_VIBRANT => ChannelSpec {
            id: "vibrant".into(),
            builtin: Some(CH_VIBRANT as u8),
            gate: ChannelGate {
                min_threshold: 4.0,
                min_hallmark: 0.0,
                min_strong_plus: 0.0,
                min_archetypes: 0,
                min_non_chain: 1.2,
                max_chain_per_segment: 1.2,
            },
            use_local_blend: true,
        },
        CH_INDIE => ChannelSpec {
            id: "indie".into(),
            builtin: Some(CH_INDIE as u8),
            gate: ChannelGate {
                min_threshold: 3.0,
                min_hallmark: 1.0,
                min_strong_plus: 2.2,
                min_archetypes: 0,
                min_non_chain: 0.0,
                max_chain_per_segment: 0.0,
            },
            use_local_blend: true,
        },
        CH_NIGHTLIFE => ChannelSpec {
            id: "nightlife".into(),
            builtin: Some(CH_NIGHTLIFE as u8),
            gate: ChannelGate {
                min_threshold: 3.2,
                min_hallmark: 1.2,
                min_strong_plus: 0.0,
                min_archetypes: 0,
                min_non_chain: 0.0,
                max_chain_per_segment: f32::INFINITY,
            },
            use_local_blend: true,
        },
        CH_FOOD => ChannelSpec {
            id: "food".into(),
            builtin: Some(CH_FOOD as u8),
            gate: ChannelGate {
                min_threshold: 3.2,
                min_hallmark: 0.0,
                min_strong_plus: 0.0,
                min_archetypes: 2,
                min_non_chain: 1.2,
                max_chain_per_segment: 0.8,
            },
            use_local_blend: true,
        },
        CH_CULTURE => ChannelSpec {
            id: "culture".into(),
            builtin: Some(CH_CULTURE as u8),
            gate: ChannelGate {
                min_threshold: 2.6,
                min_hallmark: 1.0,
                min_strong_plus: 0.0,
                min_archetypes: 0,
                min_non_chain: 0.0,
                max_chain_per_segment: 0.0,
            },
            use_local_blend: true,
        },
        CH_WATERFRONT => ChannelSpec {
            id: "waterfront".into(),
            builtin: Some(CH_WATERFRONT as u8),
            gate: ChannelGate {
                min_threshold: 1.0,
                min_hallmark: 0.0,
                min_strong_plus: 0.0,
                min_archetypes: 0,
                min_non_chain: 0.0,
                max_chain_per_segment: f32::INFINITY,
            },
            use_local_blend: false,
        },
        other => panic!("unknown builtin channel index {other}"),
    }
}

/// Default 6 built-in channel specs in canonical `0..6` order.
pub fn default_builtin_specs() -> Vec<ChannelSpec> {
    (0..CHAR_CHANNELS).map(builtin_channel_spec).collect()
}

/// Default specification for a user-defined custom channel imported via GeoJSON.
pub fn custom_channel_spec(id: impl Into<String>) -> ChannelSpec {
    ChannelSpec {
        id: id.into(),
        builtin: None,
        gate: ChannelGate {
            min_threshold: 2.0,
            min_hallmark: 0.0,
            min_strong_plus: 0.0,
            min_archetypes: 0,
            min_non_chain: 0.0,
            max_chain_per_segment: f32::INFINITY,
        },
        use_local_blend: true,
    }
}

/// Per-edge output emitted for each active channel: shared verbatim between
/// `SWCHAR01` (`routing_nibble`) and `pulse.pmtiles` (`intensity_step`, `local_step`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltEdgePulse {
    pub edge: u32,
    pub intensity_step: u8,
    pub local_step: u8,
    pub routing_nibble: u8,
}

/// Build diagnostics for one channel.
#[derive(Clone, Debug, Default)]
pub struct ChannelStats {
    pub id: String,
    pub points_in: usize,
    pub points_snapped: usize,
    pub points_street_matched: usize,
    pub active_edges: usize,
    pub active_km: f64,
}

/// Summary diagnostics across a whole character build.
#[derive(Clone, Debug, Default)]
pub struct BuildStats {
    pub n_edges: usize,
    pub active_edges: usize,
    pub channels: Vec<ChannelStats>,
}

/// Complete output of [`build_character`]: packed `SWCHAR01` sections plus
/// per-channel Pulse arrays and build statistics.
#[derive(Clone, Debug)]
pub struct BuiltCharacter {
    pub channels: Vec<ChannelMeta>,
    pub active_bits: Vec<u64>,
    pub rank_dir: Vec<u32>,
    pub values: Vec<u8>,
    /// Packed 4-bit time-of-day activity nibbles (`active_edges * 2` bytes when
    /// urban TOD data was accumulated, empty otherwise).
    pub tod_periods: Vec<u8>,
    pub per_channel_pulse: Vec<Vec<BuiltEdgePulse>>,
    pub stats: BuildStats,
}

impl BuiltCharacter {
    /// Borrows this build as a [`CharacterPayload`] ready for `graph::save_character_for`.
    pub fn payload<'a>(&'a self, meta: &'a serde_json::Value) -> CharacterPayload<'a> {
        CharacterPayload {
            channels: &self.channels,
            active_bits: &self.active_bits,
            rank_dir: &self.rank_dir,
            values: &self.values,
            tod_periods: &self.tod_periods,
            meta,
        }
    }
}

/// Runs the full street-character pipeline on `g`:
/// 1. Builds street-name intern table and surface barrier index (motorways, trunks, railways).
/// 2. Snaps all `points` via two-tier street-name / frontage snapping.
/// 3. Caps archetypes per edge, runs bounded 120 m 1D network smoothing, applies channel
///    gates, propagates onto parallel sidewalks, and computes global + 3 km local standout scores.
/// 4. Scores OSM `waterfront` geometry when `water` is provided and a `waterfront` channel exists.
/// 5. Packs active edges into sparse rank/select 4-bit nibbles (`SWCHAR01`).
pub fn build_character(g: &Graph, specs: &[ChannelSpec], points: &[CharacterPoint], water: Option<&WaterFeatures>) -> Result<BuiltCharacter> {
    let snapper = Snapper::try_new(g)?;
    build_character_with_snapper(g, &snapper, specs, points, water)
}

/// Streaming street-character builder that snaps batches of [`CharacterPoint`]s
/// directly into compact `SnappedContrib`s so continent-scale callers do not
/// retain millions of raw points, street strings, and building outlines in RAM.
///
/// Frees `StreetNameTable` before waterfront scoring and frees `BarrierIndex`
/// before packing `SWCHAR01`.
pub struct CharacterBuilder<'g, 's> {
    g: &'g Graph,
    snapper: &'s Snapper,
    specs: Vec<ChannelSpec>,
    channels: Vec<ChannelMeta>,
    names: StreetNameTable,
    barriers: BarrierIndex,
    contribs: Vec<SnappedContrib>,
    ch_stats: Vec<ChannelStats>,
}

impl<'g, 's> CharacterBuilder<'g, 's> {
    /// Initializes the street-name intern table and surface barrier index
    /// (motorways, trunks, and optional OSM rail segments).
    pub fn new(g: &'g Graph, snapper: &'s Snapper, specs: &[ChannelSpec], rail_barriers: &[([f64; 2], [f64; 2])]) -> Result<Self> {
        ensure!(
            (1..=MAX_CHAR_CHANNELS).contains(&specs.len()),
            "channel count {} out of range (expected 1..={MAX_CHAR_CHANNELS})",
            specs.len()
        );
        let channels: Vec<ChannelMeta> = specs.iter().map(ChannelSpec::meta).collect();
        let _ = validate_channels(&channels)?;
        let names = StreetNameTable::build(g);
        let barriers = BarrierIndex::build(g, rail_barriers);
        trace_mem("builder_new", format_args!("barriers_rail={}", rail_barriers.len()));
        let ch_stats: Vec<ChannelStats> = specs
            .iter()
            .map(|s| ChannelStats {
                id: s.id.clone(),
                ..ChannelStats::default()
            })
            .collect();
        Ok(Self {
            g,
            snapper,
            specs: specs.to_vec(),
            channels,
            names,
            barriers,
            contribs: Vec::new(),
            ch_stats,
        })
    }

    /// Snaps a batch of [`CharacterPoint`]s in parallel into compact snapped
    /// edge contributions; callers can drop or reuse `points` right after.
    pub fn snap_batch(&mut self, points: &[CharacterPoint]) {
        if points.is_empty() {
            return;
        }
        const SNAP_CHUNK: usize = 4096;
        let n_ch = self.specs.len();
        let g = self.g;
        let snapper = self.snapper;
        let names = &self.names;
        let barriers = &self.barriers;
        let specs = &self.specs;

        let snapped_chunks: Vec<(Vec<SnappedContrib>, Vec<[usize; 3]>)> = points
            .par_chunks(SNAP_CHUNK)
            .map(|chunk| {
                let mut out = Vec::with_capacity(chunk.len());
                let mut counts = vec![[0usize; 3]; n_ch]; // [in, snapped, street_matched]
                for pt in chunk {
                    let ch = pt.channel as usize;
                    if ch >= n_ch || !pt.weight.is_finite() || pt.weight <= 0.0 {
                        continue;
                    }
                    counts[ch][0] += 1;
                    if let Some(target) = snap::snap_point(g, snapper, names, barriers, pt) {
                        counts[ch][1] += 1;
                        if target.street_matched {
                            counts[ch][2] += 1;
                        }
                        let urban_tod = specs[ch].builtin != Some(CH_WATERFRONT as u8);
                        let tod_weights = if urban_tod {
                            pt.tod_weights
                                .map(|w| w.map(|x| if x.is_finite() { x.clamp(0.0, 1.0) } else { 0.0 }))
                                .unwrap_or_else(|| default_tod_weights(specs[ch].builtin, pt.archetype))
                        } else {
                            [0.0; 4]
                        };
                        for &(edge, share, frac) in target.slice() {
                            out.push(SnappedContrib {
                                edge,
                                frac,
                                channel: pt.channel,
                                archetype: pt.archetype,
                                tier: pt.tier,
                                chain: pt.chain,
                                weight: pt.weight * share,
                                cap: pt.cap,
                                tod_weights,
                                urban_tod,
                            });
                        }
                    }
                }
                (out, counts)
            })
            .collect();

        let added: usize = snapped_chunks.iter().map(|(v, _)| v.len()).sum();
        self.contribs.reserve(added);
        for (v, counts) in snapped_chunks {
            self.contribs.extend(v);
            for (c, [pin, psnap, pstreet]) in counts.into_iter().enumerate() {
                self.ch_stats[c].points_in += pin;
                self.ch_stats[c].points_snapped += psnap;
                self.ch_stats[c].points_street_matched += pstreet;
            }
        }
    }

    /// Runs 1D network smoothing, scores optional OSM waterfront geometry
    /// after releasing `StreetNameTable`, releases `BarrierIndex`, and packs
    /// the sparse `SWCHAR01` sidecar payload.
    pub fn finish(self, water: Option<&WaterFeatures>) -> Result<BuiltCharacter> {
        let Self {
            g,
            snapper,
            specs,
            channels,
            names,
            barriers,
            contribs,
            mut ch_stats,
        } = self;
        let n_ch = specs.len();
        let n_edges = g.n_edges();

        // Smooth and score point-fed channels (`names` is consumed and dropped right
        // after sidewalk propagation, before local-mean scoring and waterfront).
        trace_mem("before_smooth", format_args!("contribs={}", contribs.len()));
        let (scored_channels, edge_tod_nibbles) = smooth::smooth_and_score_channels(g, snapper, names, &barriers, &specs, contribs);
        trace_mem("after_smooth", format_args!("tod_edges={}", edge_tod_nibbles.len()));
        let mut per_channel_pulse: Vec<Vec<BuiltEdgePulse>> = Vec::with_capacity(n_ch);
        let mut per_channel_routing: Vec<Vec<(u32, u8)>> = Vec::with_capacity(n_ch);
        for sc in scored_channels {
            per_channel_pulse.push(sc.pulse);
            per_channel_routing.push(sc.routing);
        }

        // Score OSM waterfront geometry into the canonical waterfront slot if present.
        if let Some(wf) = water
            && let Some(wf_slot) = specs.iter().position(|s| s.builtin == Some(CH_WATERFRONT as u8))
        {
            trace_mem("before_waterfront", format_args!("segs={} polys={}", wf.segments.len(), wf.polygons.len()));
            let wf_pulses = waterfront::score_waterfront(g, wf, &barriers);
            trace_mem("after_waterfront", format_args!("wf_edges={}", wf_pulses.len()));
            if per_channel_pulse[wf_slot].is_empty() && per_channel_routing[wf_slot].is_empty() {
                per_channel_routing[wf_slot] = wf_pulses.iter().map(|p| (p.edge, p.routing_nibble)).collect();
                per_channel_pulse[wf_slot] = wf_pulses;
            } else if !wf_pulses.is_empty() {
                // Merge any custom waterfront overlay points with OSM waterfront by per-edge max.
                let mut merged_p: HashMap<u32, BuiltEdgePulse> = HashMap::with_capacity(per_channel_pulse[wf_slot].len() + wf_pulses.len());
                let mut merged_r: HashMap<u32, u8> = HashMap::with_capacity(per_channel_routing[wf_slot].len() + wf_pulses.len());
                for (e, n) in per_channel_routing[wf_slot].drain(..) {
                    merged_r.entry(e).and_modify(|cur| *cur = (*cur).max(n)).or_insert(n);
                }
                for p in per_channel_pulse[wf_slot].drain(..).chain(wf_pulses) {
                    merged_r
                        .entry(p.edge)
                        .and_modify(|cur| *cur = (*cur).max(p.routing_nibble))
                        .or_insert(p.routing_nibble);
                    if p.intensity_step > 0 {
                        merged_p
                            .entry(p.edge)
                            .and_modify(|cur| {
                                cur.intensity_step = cur.intensity_step.max(p.intensity_step);
                                cur.local_step = cur.local_step.max(p.local_step);
                                cur.routing_nibble = cur.routing_nibble.max(p.routing_nibble);
                            })
                            .or_insert(p);
                    }
                }
                let mut list_p: Vec<BuiltEdgePulse> = merged_p.into_values().collect();
                list_p.sort_unstable_by_key(|p| p.edge);
                let mut list_r: Vec<(u32, u8)> = merged_r.into_iter().collect();
                list_r.sort_unstable_by_key(|&(e, _)| e);
                per_channel_pulse[wf_slot] = list_p;
                per_channel_routing[wf_slot] = list_r;
            }
        }
        drop(barriers);

        // Update per-channel active stats and collect sparse `(edge, slot, nibble)` triples for SWCHAR01.
        let mut triples: Vec<(u32, u8, u8)> = Vec::new();
        for (slot, routing) in per_channel_routing.iter().enumerate() {
            ch_stats[slot].active_edges = routing.len();
            ch_stats[slot].active_km = routing.iter().map(|&(e, _)| f64::from(g.edge_len(e as usize)) / 1000.0).sum();
            for &(edge, nibble) in routing {
                if nibble > 0 {
                    triples.push((edge, slot as u8, nibble.min(15)));
                }
            }
        }
        drop(per_channel_routing);

        triples.par_sort_unstable_by_key(|&(e, slot, _)| (e, slot));

        // Pack sparse active edges into `active_bits`, `rank_dir`, 4-bit `values`,
        // and optional 2-byte `tod_periods` aligned 1:1 with active edges.
        let stride = n_ch.div_ceil(2);
        let mut active_bits = vec![0u64; n_edges.div_ceil(64)];
        let mut values = Vec::new();
        let mut tod_periods_raw: Vec<u8> = Vec::new();
        let mut any_tod = false;
        let mut active_edges = 0usize;

        let mut i = 0;
        while i < triples.len() {
            let edge = triples[i].0;
            let mut nibbles = [0u8; MAX_CHAR_CHANNELS];
            while i < triples.len() && triples[i].0 == edge {
                let slot = triples[i].1 as usize;
                nibbles[slot] = nibbles[slot].max(triples[i].2);
                i += 1;
            }
            let e = edge as usize;
            active_bits[e >> 6] |= 1u64 << (e & 63);
            for b in 0..stride {
                let lo = nibbles[b * 2];
                let hi = if b * 2 + 1 < n_ch { nibbles[b * 2 + 1] } else { 0 };
                values.push(lo | (hi << 4));
            }
            if let Some(&t) = edge_tod_nibbles.get(&edge) {
                tod_periods_raw.push(t[0] | (t[1] << 4));
                tod_periods_raw.push(t[2] | (t[3] << 4));
                any_tod = true;
            } else {
                tod_periods_raw.push(0);
                tod_periods_raw.push(0);
            }
            active_edges += 1;
        }

        let tod_periods = if any_tod { tod_periods_raw } else { Vec::new() };
        let rank_dir = build_rank_dir(&active_bits, n_edges)?;

        Ok(BuiltCharacter {
            channels,
            active_bits,
            rank_dir,
            values,
            tod_periods,
            per_channel_pulse,
            stats: BuildStats {
                n_edges,
                active_edges,
                channels: ch_stats,
            },
        })
    }
}

/// Like [`build_character`], reusing an already-constructed [`Snapper`].
pub fn build_character_with_snapper(
    g: &Graph,
    snapper: &Snapper,
    specs: &[ChannelSpec],
    points: &[CharacterPoint],
    water: Option<&WaterFeatures>,
) -> Result<BuiltCharacter> {
    let rail_segs = water.map_or(&[][..], |w| w.rail_barriers.as_slice());
    let mut builder = CharacterBuilder::new(g, snapper, specs, rail_segs)?;
    builder.snap_batch(points);
    builder.finish(water)
}
