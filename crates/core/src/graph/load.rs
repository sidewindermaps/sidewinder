//! Loading, memory-mapping, and validating `.swmap` (v4/v5) graph files.

use super::Graph;
use super::sections::{MAGIC, MAGIC_V5};
use super::types::{ColdWay, FacilityFacts, FerryInfo, GraphLayout, HotEdge, HotWay, NONE, RidingSpeed, WayInfo, str_at};
use crate::kinds::Climb;
use crate::sections::{self, MappedSections};
use anyhow::{Context, Result, bail, ensure};
use bytemuck::Pod;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Maximum stretch count for automatic full O(N) element-by-element validation
/// during `graph::load`. Larger regional/continental graphs validate headers,
/// alignments, section lengths, boundary offsets, coverage, and snap headers in
/// O(1) so mmap startup stays lazy; call `load_verified` for full O(N) checks.
pub(super) const DEEP_VERIFY_EDGE_LIMIT: usize = 1_000_000;

/// Opens, memory-maps, validates, and loads a v4 or v5 `.swmap` graph and its
/// optional `.areas` sidecar. Failed loads never leak `Mmap`.
pub fn load(path: &Path) -> Result<Graph> {
    load_inner(path, false)
}

/// Like `load`, but always runs full O(N) element-by-element cross-section
/// verification regardless of graph size (faulting cold pages from disk).
///
/// Checks that `graph_id` is present and 16 bytes long, without recomputing
/// the SHA-256 content digest across all sections; call [`super::compute_graph_id`]
/// when full cryptographic digest verification is needed.
pub fn load_verified(path: &Path) -> Result<Graph> {
    load_inner(path, true)
}

fn load_inner(path: &Path, force_deep: bool) -> Result<Graph> {
    let (secs, magic) = MappedSections::open_any(path, &[MAGIC, MAGIC_V5])?;
    let is_v5 = &magic == MAGIC_V5;
    let mincore_reliable = secs.mincore_reliable();
    validate_mapped_sections(&secs, is_v5, true, force_deep).with_context(|| format!("reading {}", path.display()))?;
    let found = secs.into_leaked();
    let mut g = build_from_map(&found, is_v5, true).with_context(|| format!("reading {}", path.display()))?;
    g.mincore_reliable = mincore_reliable;
    Ok(g.with_areas(path, force_deep).with_character(path, force_deep))
}

/// Read sections from a permanent mapping (as `load` does), without sidecars.
pub fn from_bytes(bytes: &'static [u8]) -> Result<Graph> {
    from_bytes_inner(bytes, true)
}

/// Read sections from a partially-built graph mapping during streaming build
/// passes (before startup sections and `graph_id` are finalized).
#[doc(hidden)]
pub fn from_bytes_partial(bytes: &'static [u8]) -> Result<Graph> {
    from_bytes_inner(bytes, false)
}

fn from_bytes_inner(bytes: &'static [u8], require_complete: bool) -> Result<Graph> {
    if bytes.len() < 8 {
        bail!("not a Sidewinder graph");
    }
    let (magic, is_v5) = if &bytes[..8] == MAGIC {
        (MAGIC, false)
    } else if &bytes[..8] == MAGIC_V5 {
        (MAGIC_V5, true)
    } else {
        bail!(
            "unsupported Sidewinder graph header ({}); rebuild it with this version (expected {} or {})",
            String::from_utf8_lossy(&bytes[..8]),
            String::from_utf8_lossy(MAGIC),
            String::from_utf8_lossy(MAGIC_V5)
        );
    };
    let table = sections::parse_table(bytes, magic)?;
    let found: HashMap<String, &'static [u8]> = table.into_iter().map(|(n, r)| (n, &bytes[r])).collect();
    validate_found(&found, is_v5, require_complete)?;
    build_from_map(&found, is_v5, require_complete)
}

fn try_cast<'a, T: Pod>(bytes: &'a [u8], name: &str) -> Result<&'a [T]> {
    if bytes.is_empty() {
        return Ok(&[]);
    }
    bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("section {name}: {e:?}"))
}

fn req<'a>(get: &impl Fn(&str) -> Option<&'a [u8]>, name: &str) -> Result<&'a [u8]> {
    get(name).with_context(|| format!("graph has no {name}"))
}

fn opt_cast<'a, T: Pod>(get: &impl Fn(&str) -> Option<&'a [u8]>, name: &str) -> Result<&'a [T]> {
    match get(name) {
        Some(b) => try_cast(b, name),
        None => Ok(&[]),
    }
}

pub(super) fn validate_mapped_sections(secs: &MappedSections, is_v5: bool, require_complete: bool, force_deep: bool) -> Result<()> {
    validate_sections(&|name| secs.get(name), is_v5, require_complete, force_deep)
}

fn validate_found(found: &HashMap<String, &[u8]>, is_v5: bool, require_complete: bool) -> Result<()> {
    validate_sections(&|name| found.get(name).copied(), is_v5, require_complete, false)
}

enum FormatSections<'a> {
    V4 {
        edge_from: &'a [u32],
        edge_to: &'a [u32],
        edge_way: &'a [u32],
        edge_len: &'a [f32],
        edge_climb: &'a [Climb],
        ways: &'a [WayInfo],
    },
    V5 {
        edges_hot: &'a [HotEdge],
        edge_climb_q: &'a [crate::kinds::Climb8],
        ways_hot: &'a [HotWay],
        ways_cold: &'a [ColdWay],
    },
}

struct ParsedSections<'a> {
    node_coord: &'a [[i32; 2]],
    node_flags: &'a [u32],
    node_osm: &'a [i64],
    edge_geom: &'a [u32],
    geom: &'a [[i32; 2]],
    geom_ele: &'a [i16],
    first_out: &'a [u32],
    arc_de: &'a [u32],
    de_bearing: &'a [[u16; 2]],
    way_flags: &'a [u32],
    ferries: &'a [FerryInfo],
    way_sides: &'a [u8],
    str_offsets: &'a [u32],
    str_bytes: &'a [u8],
    fmt_secs: FormatSections<'a>,
    turn_bans: &'a [[u32; 2]],
    facility_facts: &'a [FacilityFacts],
    riding_speeds: &'a [RidingSpeed],
    street_context: &'a [[u32; 3]],
    context_geom: &'a [[i32; 2]],
    via_states: &'a [u32],
    via_turns: &'a [[u32; 3]],
    via_back: &'a [[u32; 2]],
    via_clones: &'a [[u32; 2]],
    car_ways: &'a [crate::car::CarWay],
    car_signs: &'a [crate::car::CarSign],
    car_exits: &'a [crate::car::CarExit],
    car_turn_bans: &'a [[u32; 2]],
    car_via_states: &'a [u32],
    car_via_turns: &'a [[u32; 3]],
    car_via_back: &'a [[u32; 2]],
    car_via_clones: &'a [[u32; 2]],
    rider_ways: &'a [crate::rider_ends::RiderWay],
    coverage: &'a [[i32; 3]],
    area: &'a [[i32; 3]],
    cross_streets: &'a [crate::crossings::Piece],
    cross_bridges: &'a [crate::crossings::Piece],
    cross_lights: &'a [crate::crossings::Piece],
    cross_stops: &'a [crate::crossings::Piece],
    car_ends: &'a [[u32; 2]],
    bike_ends: &'a [[u32; 2]],
    foot_ends: &'a [[u32; 2]],
    rider_end_bits: &'a [u32],
    rider_islands: &'a [u32],
}

impl<'a> ParsedSections<'a> {
    fn parse(get: &impl Fn(&str) -> Option<&'a [u8]>, is_v5: bool) -> Result<Self> {
        let node_coord: &[[i32; 2]] = try_cast(req(get, "node_coord")?, "node_coord")?;
        let node_flags: &[u32] = try_cast(req(get, "node_flags")?, "node_flags")?;
        let node_osm: &[i64] = try_cast(req(get, "node_osm")?, "node_osm")?;
        let edge_geom: &[u32] = try_cast(req(get, "edge_geom")?, "edge_geom")?;
        let geom: &[[i32; 2]] = try_cast(req(get, "geom")?, "geom")?;
        let geom_ele: &[i16] = try_cast(req(get, "geom_ele")?, "geom_ele")?;
        let first_out: &[u32] = try_cast(req(get, "first_out")?, "first_out")?;
        let arc_de: &[u32] = try_cast(req(get, "arc_de")?, "arc_de")?;
        let de_bearing: &[[u16; 2]] = try_cast(req(get, "de_bearing")?, "de_bearing")?;
        let way_flags: &[u32] = opt_cast(get, "way_flags")?;
        let ferries: &[FerryInfo] = opt_cast(get, "ferries")?;
        let way_sides: &[u8] = get("way_sides").unwrap_or(&[]);
        let str_offsets: &[u32] = try_cast(req(get, "str_offsets")?, "str_offsets")?;
        let str_bytes: &[u8] = req(get, "str_bytes")?;
        let _meta: &[u8] = req(get, "meta")?;
        let fmt_secs = if is_v5 {
            FormatSections::V5 {
                edges_hot: try_cast(req(get, "edges_hot")?, "edges_hot")?,
                edge_climb_q: try_cast(req(get, "edge_climb_q")?, "edge_climb_q")?,
                ways_hot: try_cast(req(get, "ways_hot")?, "ways_hot")?,
                ways_cold: try_cast(req(get, "ways_cold")?, "ways_cold")?,
            }
        } else {
            FormatSections::V4 {
                edge_from: try_cast(req(get, "edge_from")?, "edge_from")?,
                edge_to: try_cast(req(get, "edge_to")?, "edge_to")?,
                edge_way: try_cast(req(get, "edge_way")?, "edge_way")?,
                edge_len: try_cast(req(get, "edge_len")?, "edge_len")?,
                edge_climb: try_cast(req(get, "edge_climb")?, "edge_climb")?,
                ways: try_cast(req(get, "ways")?, "ways")?,
            }
        };
        let turn_bans: &[[u32; 2]] = opt_cast(get, "turn_bans")?;
        let facility_facts: &[FacilityFacts] = opt_cast(get, "facility_facts")?;
        let riding_speeds: &[RidingSpeed] = opt_cast(get, "riding_speeds")?;
        let street_context: &[[u32; 3]] = opt_cast(get, "street_context")?;
        let context_geom: &[[i32; 2]] = opt_cast(get, "context_geom")?;
        let via_states: &[u32] = opt_cast(get, "via_states")?;
        let via_turns: &[[u32; 3]] = opt_cast(get, "via_turns")?;
        let via_back: &[[u32; 2]] = opt_cast(get, "via_back")?;
        let via_clones: &[[u32; 2]] = opt_cast(get, "via_clones")?;
        let car_ways: &[crate::car::CarWay] = opt_cast(get, "car_ways")?;
        let car_signs: &[crate::car::CarSign] = opt_cast(get, "car_signs")?;
        let car_exits: &[crate::car::CarExit] = opt_cast(get, "car_exit_points")?;
        let car_turn_bans: &[[u32; 2]] = opt_cast(get, "car_turn_bans")?;
        let car_via_states: &[u32] = opt_cast(get, "car_via_states")?;
        let car_via_turns: &[[u32; 3]] = opt_cast(get, "car_via_turns")?;
        let car_via_back: &[[u32; 2]] = opt_cast(get, "car_via_back")?;
        let car_via_clones: &[[u32; 2]] = opt_cast(get, "car_via_clones")?;
        let rider_ways: &[crate::rider_ends::RiderWay] = opt_cast(get, "rider_ways")?;
        let coverage: &[[i32; 3]] = opt_cast(get, "coverage")?;
        let _coverage_bbox: &[[i32; 4]] = opt_cast(get, "coverage_bbox")?;
        let area: &[[i32; 3]] = opt_cast(get, "area")?;
        let cross_streets: &[crate::crossings::Piece] = opt_cast(get, "cross_streets")?;
        let cross_bridges: &[crate::crossings::Piece] = opt_cast(get, "cross_bridges")?;
        let cross_lights: &[crate::crossings::Piece] = opt_cast(get, "cross_lights")?;
        let cross_stops: &[crate::crossings::Piece] = opt_cast(get, "cross_stops")?;
        let _near_signals: &[u32] = opt_cast(get, "near_signals")?;
        let car_ends: &[[u32; 2]] = opt_cast(get, "car_ends")?;
        let _car_islands: &[u32] = opt_cast(get, "car_islands")?;
        let bike_ends: &[[u32; 2]] = opt_cast(get, "bike_ends")?;
        let foot_ends: &[[u32; 2]] = opt_cast(get, "foot_ends")?;
        let rider_end_bits: &[u32] = opt_cast(get, "rider_end_bits")?;
        let rider_islands: &[u32] = opt_cast(get, "rider_islands")?;
        Ok(Self {
            node_coord,
            node_flags,
            node_osm,
            edge_geom,
            geom,
            geom_ele,
            first_out,
            arc_de,
            de_bearing,
            way_flags,
            ferries,
            way_sides,
            str_offsets,
            str_bytes,
            fmt_secs,
            turn_bans,
            facility_facts,
            riding_speeds,
            street_context,
            context_geom,
            via_states,
            via_turns,
            via_back,
            via_clones,
            car_ways,
            car_signs,
            car_exits,
            car_turn_bans,
            car_via_states,
            car_via_turns,
            car_via_back,
            car_via_clones,
            rider_ways,
            coverage,
            area,
            cross_streets,
            cross_bridges,
            cross_lights,
            cross_stops,
            car_ends,
            bike_ends,
            foot_ends,
            rider_end_bits,
            rider_islands,
        })
    }
}

#[derive(Clone, Copy)]
struct SectionCounts {
    n_nodes: usize,
    n_edges: usize,
    n_ways: usize,
    n_dirs: usize,
    n_strings: usize,
}

/// Cross-section invariant validation on borrowed bytes (runs before any
/// mapping is leaked, so corrupt files return `Err` cleanly with zero leak).
/// Always validates O(1) structural invariants (section alignment, lengths, CSR
/// endpoints, coverage rows, and snap header); runs full O(N) element scans when
/// `force_deep` is set or `n_edges <= DEEP_VERIFY_EDGE_LIMIT`.
fn validate_sections<'a>(get: &impl Fn(&str) -> Option<&'a [u8]>, is_v5: bool, require_complete: bool, force_deep: bool) -> Result<()> {
    let s = ParsedSections::parse(get, is_v5)?;
    let counts = validate_header_and_lengths(&s, get, require_complete)?;
    if !force_deep && counts.n_edges > DEEP_VERIFY_EDGE_LIMIT {
        return Ok(());
    }
    validate_topology_and_ways(&s, counts)?;
    validate_way_tables(&s, counts.n_ways, counts.n_strings)?;
    validate_car_and_restrictions(&s, counts)?;
    validate_context_crossings_and_ends(&s, counts)?;
    Ok(())
}

fn validate_header_and_lengths<'a>(s: &ParsedSections<'a>, get: &impl Fn(&str) -> Option<&'a [u8]>, require_complete: bool) -> Result<SectionCounts> {
    let n_nodes = s.node_coord.len();
    let (n_edges, n_ways) = match s.fmt_secs {
        FormatSections::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            edge_climb,
            ways,
        } => {
            let ne = edge_from.len();
            ensure!(edge_to.len() == ne, "edge_to length {} != {ne}", edge_to.len());
            ensure!(edge_way.len() == ne, "edge_way length {} != {ne}", edge_way.len());
            ensure!(edge_len.len() == ne, "edge_len length {} != {ne}", edge_len.len());
            ensure!(edge_climb.len() == ne, "edge_climb length {} != {ne}", edge_climb.len());
            (ne, ways.len())
        }
        FormatSections::V5 {
            edges_hot,
            edge_climb_q,
            ways_hot,
            ways_cold,
        } => {
            let ne = edges_hot.len();
            let nw = ways_hot.len();
            ensure!(edge_climb_q.len() == ne, "edge_climb_q length {} != {ne}", edge_climb_q.len());
            ensure!(ways_cold.len() == nw, "ways_cold length {} != {nw}", ways_cold.len());
            (ne, nw)
        }
    };
    let n_dirs = n_edges.checked_mul(2).context("edge count overflows direction space")?;

    ensure!(s.node_flags.len() == n_nodes, "node_flags length {} != {n_nodes}", s.node_flags.len());
    ensure!(s.node_osm.len() == n_nodes, "node_osm length {} != {n_nodes}", s.node_osm.len());
    ensure!(s.first_out.len() == n_nodes + 1, "first_out length {} != {}", s.first_out.len(), n_nodes + 1);
    ensure!(s.edge_geom.len() == n_edges + 1, "edge_geom length {} != {}", s.edge_geom.len(), n_edges + 1);
    ensure!(s.geom_ele.len() == s.geom.len(), "geom_ele length {} != {}", s.geom_ele.len(), s.geom.len());
    ensure!(s.arc_de.len() == n_dirs, "arc_de length {} != {n_dirs}", s.arc_de.len());
    ensure!(s.de_bearing.len() == n_dirs, "de_bearing length {} != {n_dirs}", s.de_bearing.len());
    ensure!(
        s.way_flags.is_empty() || s.way_flags.len() == n_ways,
        "way_flags length {} != {n_ways}",
        s.way_flags.len()
    );
    ensure!(
        s.way_sides.is_empty() || s.way_sides.len() == n_ways,
        "way_sides length {} != {n_ways}",
        s.way_sides.len()
    );
    ensure!(
        s.car_ways.is_empty() || s.car_ways.len() == n_ways,
        "car_ways length {} != {n_ways}",
        s.car_ways.len()
    );

    // O(1) boundary, metadata, coverage, and snap header checks (zero bulk page faults).
    ensure!(s.first_out[0] == 0 && s.first_out[n_nodes] as usize == n_dirs, "invalid first_out bounds");
    ensure!(s.edge_geom[0] == 0 && s.edge_geom[n_edges] as usize == s.geom.len(), "invalid edge_geom bounds");
    if let Some(&last_offset) = s.str_offsets.last() {
        ensure!(s.str_offsets[0] == 0 && last_offset as usize == s.str_bytes.len(), "invalid str_offsets bounds");
    } else {
        ensure!(s.str_bytes.is_empty(), "str_bytes non-empty with empty str_offsets");
    }
    let n_strings = s.str_offsets.len().saturating_sub(1);
    ensure!(
        n_strings >= 1 || (n_ways == 0 && s.facility_facts.is_empty() && s.car_signs.is_empty() && s.car_exits.is_empty()),
        "string table is empty while string-referencing sections are non-empty"
    );
    validate_coverage_rows(s.coverage, "coverage")?;
    validate_coverage_rows(s.area, "area")?;
    if let Some(snap) = get("snap")
        && !snap.is_empty()
    {
        crate::snap::Snapper::validate_bytes(snap, n_edges).context("invalid snap section")?;
    }
    if require_complete {
        let id = req(get, "graph_id")?;
        ensure!(id.len() == 16, "graph_id length {} != 16", id.len());
        let rider_words = n_edges.div_ceil(32) * 2;
        ensure!(
            s.rider_end_bits.is_empty() || s.rider_end_bits.len() == rider_words,
            "rider_end_bits length {} != {rider_words}",
            s.rider_end_bits.len()
        );
        ensure!(
            s.rider_islands.is_empty() || s.rider_islands.len() == rider_words,
            "rider_islands length {} != {rider_words}",
            s.rider_islands.len()
        );
    }
    Ok(SectionCounts {
        n_nodes,
        n_edges,
        n_ways,
        n_dirs,
        n_strings,
    })
}

fn nonneg_finite(v: f32) -> bool {
    v.is_finite() && v >= 0.0
}

fn valid_bike_priority(v: f32) -> bool {
    v.is_finite() && (0.0..=1.5).contains(&v)
}

fn valid_maxspeed(v: f32) -> bool {
    v.is_nan() || nonneg_finite(v)
}

fn validate_csr_arcs(first_out: &[u32], arc_de: &[u32], n_dirs: usize, edge_tail: impl Fn(usize, bool) -> u32) -> Result<()> {
    let mut seen_de = vec![0u64; n_dirs.div_ceil(64)];
    for (v, win) in first_out.windows(2).enumerate() {
        for &de in &arc_de[win[0] as usize..win[1] as usize] {
            let tail = edge_tail((de >> 1) as usize, de & 1 == 1);
            ensure!(tail as usize == v, "arc_de {de} at node {v} has tail {tail}");
            let idx = de as usize;
            let word = &mut seen_de[idx >> 6];
            let mask = 1u64 << (idx & 63);
            ensure!(*word & mask == 0, "duplicate arc_de {de}");
            *word |= mask;
        }
    }
    Ok(())
}

fn validate_topology_and_ways(s: &ParsedSections<'_>, counts: SectionCounts) -> Result<()> {
    let SectionCounts {
        n_nodes,
        n_ways,
        n_dirs,
        n_strings,
        ..
    } = counts;
    ensure!(s.first_out.windows(2).all(|w| w[0] <= w[1]), "first_out is not monotone");
    ensure!(
        s.edge_geom.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] >= 2),
        "edge_geom is not monotone or has edge with fewer than 2 points"
    );
    if !s.str_offsets.is_empty() {
        ensure!(s.str_offsets.windows(2).all(|w| w[0] <= w[1]), "str_offsets is not monotone");
    }
    ensure!(s.arc_de.iter().all(|&d| (d as usize) < n_dirs), "arc_de out of range");

    match s.fmt_secs {
        FormatSections::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            ways,
            ..
        } => {
            ensure!(edge_from.iter().all(|&v| (v as usize) < n_nodes), "edge_from out of range");
            ensure!(edge_to.iter().all(|&v| (v as usize) < n_nodes), "edge_to out of range");
            ensure!(edge_way.iter().all(|&w| (w as usize) < n_ways), "edge_way out of range");
            validate_csr_arcs(s.first_out, s.arc_de, n_dirs, |e, bwd| if bwd { edge_to[e] } else { edge_from[e] })?;
            ensure!(edge_len.iter().all(|&l| nonneg_finite(l)), "edge_len must be finite and nonnegative");
            ensure!(
                ways.iter().all(|w| {
                    nonneg_finite(w.bike_speed_fwd)
                        && nonneg_finite(w.bike_speed_bwd)
                        && valid_bike_priority(w.bike_priority)
                        && valid_maxspeed(w.maxspeed_fwd)
                        && valid_maxspeed(w.maxspeed_bwd)
                        && w.level <= crate::kinds::BUSY
                        && w.infra_for(false) <= crate::kinds::INFRA_PATH
                        && w.infra_for(true) <= crate::kinds::INFRA_PATH
                }),
                "way bike speed, priority, maxspeed, level, or infra invalid"
            );
            ensure!(
                ways.iter()
                    .all(|w| (w.name as usize) < n_strings && (w.ref_ as usize) < n_strings && (w.surface as usize) < n_strings),
                "way string id out of range"
            );
        }
        FormatSections::V5 {
            edges_hot,
            ways_hot,
            ways_cold,
            ..
        } => {
            ensure!(
                edges_hot
                    .iter()
                    .all(|he| (he.from as usize) < n_nodes && (he.to as usize) < n_nodes && (he.way as usize) < n_ways && nonneg_finite(he.len)),
                "edges_hot endpoint, way, or length invalid"
            );
            validate_csr_arcs(s.first_out, s.arc_de, n_dirs, |e, bwd| if bwd { edges_hot[e].to } else { edges_hot[e].from })?;
            ensure!(
                ways_cold
                    .iter()
                    .all(|w| (w.name as usize) < n_strings && (w.ref_ as usize) < n_strings && (w.surface as usize) < n_strings),
                "ways_cold string id out of range"
            );
            for (i, (wh, wc)) in ways_hot.iter().zip(ways_cold).enumerate() {
                ensure!(
                    nonneg_finite(wh.bike_speed_fwd) && nonneg_finite(wh.bike_speed_bwd),
                    "ways_hot[{i}] bike speed must be finite and nonnegative"
                );
                ensure!(
                    valid_bike_priority(wh.bike_priority),
                    "ways_hot[{i}] bike_priority {} must be finite and in 0.0..=1.5",
                    wh.bike_priority
                );
                ensure!(
                    valid_maxspeed(wh.maxspeed_fwd) && valid_maxspeed(wh.maxspeed_bwd),
                    "ways_hot[{i}] maxspeed must be NaN or finite nonnegative"
                );
                ensure!(wh.level() <= crate::kinds::BUSY, "ways_hot[{i}] level {} out of range", wh.level());
                ensure!(
                    wh.infra_for(false) <= crate::kinds::INFRA_PATH && wh.infra_for(true) <= crate::kinds::INFRA_PATH,
                    "ways_hot[{i}] infra {:#x} out of range",
                    wh.infra
                );
                ensure!(wh.smooth_extra & 0xc0 == 0, "ways_hot[{i}] reserved smooth_extra bits set");
                let expected_rough = crate::kinds::is_rough(str_at(s.str_offsets, s.str_bytes, wc.surface));
                ensure!(wh.is_rough() == expected_rough, "ways_hot[{i}] rough flag disagrees with surface");
                let expected_named = !str_at(s.str_offsets, s.str_bytes, wc.name).is_empty();
                let expected_tag = if expected_named { HotWay::compute_name_tag(wc.name) } else { 0 };
                ensure!(
                    wh.has_name() == expected_named && wh.name_tag == expected_tag,
                    "ways_hot[{i}] name flag/tag disagrees with ways_cold"
                );
            }
        }
    }
    Ok(())
}

fn validate_way_tables(s: &ParsedSections<'_>, n_ways: usize, n_strings: usize) -> Result<()> {
    ensure!(
        s.ferries
            .iter()
            .all(|f| (f.way as usize) < n_ways && nonneg_finite(f.length_m) && (f.duration_s.is_nan() || nonneg_finite(f.duration_s))),
        "ferries entry out of range or invalid"
    );
    ensure!(s.ferries.windows(2).all(|w| w[0].way < w[1].way), "ferries not strictly sorted");
    ensure!(
        s.facility_facts
            .iter()
            .all(|f| (f.way as usize) < n_ways && (f.surface as usize) < n_strings && nonneg_finite(f.speed)),
        "facility_facts index or speed invalid"
    );
    ensure!(
        s.facility_facts.windows(2).all(|w| (w[0].way, w[0].against) < (w[1].way, w[1].against)),
        "facility_facts not strictly sorted"
    );
    ensure!(
        s.riding_speeds
            .iter()
            .all(|r| (r.way as usize) < n_ways && nonneg_finite(r.fwd) && nonneg_finite(r.bwd)),
        "riding_speeds way or speed invalid"
    );
    ensure!(s.riding_speeds.windows(2).all(|w| w[0].way < w[1].way), "riding_speeds not strictly sorted");
    ensure!(
        s.rider_ways.iter().all(|r| (r.way as usize) < n_ways && valid_bike_priority(r.bike_priority)),
        "rider_ways way out of range or bike_priority invalid"
    );
    ensure!(s.rider_ways.windows(2).all(|w| w[0].way < w[1].way), "rider_ways not strictly sorted");
    Ok(())
}

fn validate_car_and_restrictions(s: &ParsedSections<'_>, counts: SectionCounts) -> Result<()> {
    let SectionCounts {
        n_nodes,
        n_edges,
        n_ways,
        n_dirs,
        n_strings,
    } = counts;
    ensure!(
        s.car_signs.iter().all(|sign| {
            (sign.way as usize) < n_ways
                && (sign.destination as usize) < n_strings
                && (sign.destination_ref as usize) < n_strings
                && (sign.junction_ref as usize) < n_strings
        }),
        "car_signs index out of range"
    );
    ensure!(s.car_signs.windows(2).all(|w| w[0].way < w[1].way), "car_signs not strictly sorted");
    ensure!(
        s.car_exits.iter().all(|e| {
            (e.ref_ as usize) < n_strings
                && (e.name as usize) < n_strings
                && if e.point == NONE {
                    (e.location as usize) < n_nodes
                } else {
                    let loc = e.location as usize;
                    loc < n_edges && (e.point as usize) < (s.edge_geom[loc + 1] - s.edge_geom[loc]) as usize
                }
        }),
        "car_exits index out of range"
    );
    ensure!(s.car_exits.windows(2).all(|w| w[0].node < w[1].node), "car_exits not strictly sorted");
    validate_turn_bans(s.turn_bans, n_dirs, "turn_bans")?;
    validate_turn_bans(s.car_turn_bans, n_dirs, "car_turn_bans")?;
    validate_via_tables(s.via_states, s.via_turns, s.via_back, s.via_clones, n_dirs, "")?;
    validate_via_tables(s.car_via_states, s.car_via_turns, s.car_via_back, s.car_via_clones, n_dirs, "car_")?;
    Ok(())
}

fn validate_context_crossings_and_ends(s: &ParsedSections<'_>, counts: SectionCounts) -> Result<()> {
    let SectionCounts { n_nodes, n_edges, .. } = counts;
    ensure!(
        s.street_context
            .iter()
            .all(|c| (c[0] as usize) < n_edges && c[1] <= c[2] && c[2] - c[1] >= 2 && (c[2] as usize) <= s.context_geom.len()),
        "street_context out of range"
    );
    ensure!(s.street_context.windows(2).all(|w| w[0][0] < w[1][0]), "street_context not strictly sorted");
    validate_edge_pieces(s.cross_streets, n_edges, s.edge_geom, "cross_streets")?;
    validate_edge_pieces(s.cross_bridges, n_edges, s.edge_geom, "cross_bridges")?;
    validate_node_pieces(s.cross_lights, n_nodes, "cross_lights")?;
    validate_node_pieces(s.cross_stops, n_nodes, "cross_stops")?;
    for (ends, label) in [(s.car_ends, "car_ends"), (s.bike_ends, "bike_ends"), (s.foot_ends, "foot_ends")] {
        ensure!(ends.iter().all(|r| (r[0] as usize) < n_edges), "{label} edge out of range");
        ensure!(ends.windows(2).all(|w| w[0][0] < w[1][0]), "{label} not strictly sorted");
    }
    Ok(())
}

fn validate_coverage_rows(rows: &[[i32; 3]], label: &str) -> Result<()> {
    ensure!(
        rows.iter().all(|r| r[1] <= r[2] && r[0] < i32::MAX && r[2] < i32::MAX),
        "{label} row bounds invalid"
    );
    ensure!(
        rows.windows(2).all(|w| w[0][0] < w[1][0] || (w[0][0] == w[1][0] && w[0][2] < w[1][1])),
        "{label} rows not sorted and non-overlapping"
    );
    Ok(())
}

fn validate_turn_bans(bans: &[[u32; 2]], n_dirs: usize, label: &str) -> Result<()> {
    ensure!(
        bans.iter().all(|b| (b[0] as usize) < n_dirs && (b[1] as usize) < n_dirs),
        "{label} direction out of range"
    );
    ensure!(bans.windows(2).all(|w| w[0] <= w[1]), "{label} not sorted");
    Ok(())
}

fn validate_via_tables(states: &[u32], turns: &[[u32; 3]], back: &[[u32; 2]], clones: &[[u32; 2]], n_dirs: usize, prefix: &str) -> Result<()> {
    ensure!(states.iter().all(|&d| (d as usize) < n_dirs), "{prefix}via_states direction out of range");
    let n_states = n_dirs.checked_add(states.len()).context("via state count overflows")?;
    ensure!(n_states <= NONE as usize, "via state count overflows NONE sentinel");
    ensure!(
        turns
            .iter()
            .all(|r| (r[0] as usize) < n_states && (r[1] as usize) < n_dirs && (r[2] == NONE || (r[2] as usize) < n_states)),
        "{prefix}via_turns state out of range"
    );
    ensure!(turns.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_turns not sorted");
    ensure!(
        back.iter().all(|r| (r[0] as usize) < n_states && (r[1] as usize) < n_states),
        "{prefix}via_back state out of range"
    );
    ensure!(back.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_back not sorted");
    ensure!(
        clones.iter().all(|r| (r[0] as usize) < n_dirs && (r[1] as usize) < n_states),
        "{prefix}via_clones state out of range"
    );
    ensure!(clones.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_clones not sorted");
    Ok(())
}

fn validate_node_pieces(pieces: &[crate::crossings::Piece], n_nodes: usize, label: &str) -> Result<()> {
    ensure!(pieces.iter().all(|p| (p.owner as usize) < n_nodes), "{label} node out of range");
    ensure!(pieces.windows(2).all(|w| w[0].key <= w[1].key), "{label} not sorted by key");
    Ok(())
}

fn validate_edge_pieces(pieces: &[crate::crossings::Piece], n_edges: usize, edge_geom: &[u32], label: &str) -> Result<()> {
    ensure!(
        pieces.iter().all(|p| {
            let e = p.owner as usize;
            e < n_edges
                && (p.segment as usize)
                    .checked_add(1)
                    .is_some_and(|next| next < (edge_geom[e + 1] - edge_geom[e]) as usize)
        }),
        "{label} edge/segment out of range"
    );
    ensure!(pieces.windows(2).all(|w| w[0].key <= w[1].key), "{label} not sorted by key");
    Ok(())
}

fn build_from_map(found: &HashMap<String, &'static [u8]>, is_v5: bool, require_complete: bool) -> Result<Graph> {
    let get = |n: &str| -> Result<&'static [u8]> { found.get(n).copied().with_context(|| format!("graph has no {n}")) };
    let opt = |n: &str| -> &'static [u8] { found.get(n).copied().unwrap_or(&[]) };
    fn cast<T: Pod>(b: &'static [u8], n: &str) -> Result<&'static [T]> {
        if b.is_empty() {
            return Ok(&[]);
        }
        bytemuck::try_cast_slice(b).map_err(|e| anyhow::anyhow!("section {n}: {e:?}"))
    }
    let graph_id: [u8; 16] = if require_complete {
        get("graph_id")?.try_into().context("graph_id must be 16 bytes")?
    } else {
        found.get("graph_id").and_then(|b| (*b).try_into().ok()).unwrap_or([0; 16])
    };
    let layout = if is_v5 {
        GraphLayout::V5 {
            edges_hot: cast(get("edges_hot")?, "edges_hot")?,
            edge_climb_q: cast(get("edge_climb_q")?, "edge_climb_q")?,
            ways_hot: cast(get("ways_hot")?, "ways_hot")?,
            ways_cold: cast(get("ways_cold")?, "ways_cold")?,
        }
    } else {
        GraphLayout::V4 {
            edge_from: cast(get("edge_from")?, "edge_from")?,
            edge_to: cast(get("edge_to")?, "edge_to")?,
            edge_way: cast(get("edge_way")?, "edge_way")?,
            edge_len: cast(get("edge_len")?, "edge_len")?,
            edge_climb: cast(get("edge_climb")?, "edge_climb")?,
            ways: cast(get("ways")?, "ways")?,
        }
    };
    let way_sides = opt("way_sides");
    Ok(Graph {
        graph_id,
        car_ways: cast(opt("car_ways"), "car_ways")?,
        car_signs: cast(opt("car_signs"), "car_signs")?,
        car_exit_index: OnceLock::new(),
        car_exits: cast(opt("car_exit_points"), "car_exit_points")?,
        car_turn_bans: cast(opt("car_turn_bans"), "car_turn_bans")?,
        car_via_states: cast(opt("car_via_states"), "car_via_states")?,
        car_via_turns: cast(opt("car_via_turns"), "car_via_turns")?,
        car_via_back: cast(opt("car_via_back"), "car_via_back")?,
        car_via_clones: cast(opt("car_via_clones"), "car_via_clones")?,
        car_ends: cast(opt("car_ends"), "car_ends")?,
        car_islands: cast(opt("car_islands"), "car_islands")?,
        rider_ways: cast(opt("rider_ways"), "rider_ways")?,
        bike_ends: cast(opt("bike_ends"), "bike_ends")?,
        foot_ends: cast(opt("foot_ends"), "foot_ends")?,
        rider_end_bits: cast(opt("rider_end_bits"), "rider_end_bits")?,
        rider_islands: cast(opt("rider_islands"), "rider_islands")?,
        rider_area_bits: OnceLock::new(),
        car_roads: true,
        coverage: cast(opt("coverage"), "coverage")?,
        coverage_bbox: cast(opt("coverage_bbox"), "coverage_bbox")?,
        area: cast(opt("area"), "area")?,
        cross_streets: cast(opt("cross_streets"), "cross_streets")?,
        cross_bridges: cast(opt("cross_bridges"), "cross_bridges")?,
        cross_lights: cast(opt("cross_lights"), "cross_lights")?,
        cross_stops: cast(opt("cross_stops"), "cross_stops")?,
        near_signals: cast(opt("near_signals"), "near_signals")?,
        node_coord: cast(get("node_coord")?, "node_coord")?,
        node_flags: cast(get("node_flags")?, "node_flags")?,
        node_osm: cast(get("node_osm")?, "node_osm")?,
        layout,
        edge_geom: cast(get("edge_geom")?, "edge_geom")?,
        geom: cast(get("geom")?, "geom")?,
        geom_ele: cast(get("geom_ele")?, "geom_ele")?,
        first_out: cast(get("first_out")?, "first_out")?,
        arc_de: cast(get("arc_de")?, "arc_de")?,
        turn_bans: cast(opt("turn_bans"), "turn_bans")?,
        via_states: cast(opt("via_states"), "via_states")?,
        via_turns: cast(opt("via_turns"), "via_turns")?,
        via_back: cast(opt("via_back"), "via_back")?,
        via_clones: cast(opt("via_clones"), "via_clones")?,
        de_bearing: cast(get("de_bearing")?, "de_bearing")?,
        way_flags: cast(opt("way_flags"), "way_flags")?,
        ferries: cast(opt("ferries"), "ferries")?,
        way_sides,
        facility_facts: cast(opt("facility_facts"), "facility_facts")?,
        riding_speeds: cast(opt("riding_speeds"), "riding_speeds")?,
        street_context: cast(opt("street_context"), "street_context")?,
        street_context_bits: OnceLock::new(),
        context_geom: cast(opt("context_geom"), "context_geom")?,
        str_offsets: cast(get("str_offsets")?, "str_offsets")?,
        str_bytes: get("str_bytes")?,
        meta: get("meta")?,
        snap: opt("snap"),
        edge_area: &[],
        edge_area_hash_cache: OnceLock::new(),
        path_names: &[],
        parks: None,
        sights: &[],
        character: None,
        default_nearby_signals: OnceLock::new(),
        custom_nearby_signals: Mutex::new(Vec::new()),
        default_nearby_stops: OnceLock::new(),
        custom_nearby_stops: Mutex::new(Vec::new()),
        mincore_reliable: true,
    })
}
