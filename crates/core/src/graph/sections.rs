//! Binary `.swmap` (v4/v5) section layout, content digest, serialization, and upgrade.

use super::Graph;
use super::areas::{AREAS_MAGIC, areas_path, validate_areas_sections};
use super::load::validate_mapped_sections;
use super::types::{ColdWay, GraphLayout, HotEdge, HotWay, WayInfo, split_way};
use crate::kinds::{Climb, Climb8};
use crate::sections::{self, MappedSections};
use crate::sha256;
use anyhow::{Context, Result, ensure};
use std::path::Path;

/// The v4 graph file format (default build output during v4 -> v5 migration).
pub const FORMAT: u32 = 4;
pub const MAGIC: &[u8; 8] = b"SWMAP004";
/// The v5 hot/cold graph file format (`HotEdge`, `Climb8`, split `HotWay`/`ColdWay`).
pub const FORMAT_V5: u32 = 5;
pub const MAGIC_V5: &[u8; 8] = b"SWMAP005";

/// Every section in a v4 `.swmap` file, in on-disk order.
pub const SECTION_NAMES: &[&str] = &[
    "node_coord",
    "node_flags",
    "node_osm",
    "edge_from",
    "edge_to",
    "edge_way",
    "edge_len",
    "edge_geom",
    "geom",
    "edge_climb",
    "geom_ele",
    "first_out",
    "arc_de",
    "de_bearing",
    "ways",
    "way_flags",
    "ferries",
    "way_sides",
    "str_offsets",
    "str_bytes",
    "meta",
    "turn_bans",
    "facility_facts",
    "riding_speeds",
    "street_context",
    "context_geom",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "car_ways",
    "car_signs",
    "car_exit_points",
    "car_turn_bans",
    "car_via_states",
    "car_via_turns",
    "car_via_back",
    "car_via_clones",
    "rider_ways",
    "snap",
    "coverage",
    "coverage_bbox",
    "area",
    "cross_streets",
    "cross_bridges",
    "cross_lights",
    "cross_stops",
    "near_signals",
    "car_ends",
    "car_islands",
    "bike_ends",
    "foot_ends",
    "rider_end_bits",
    "rider_islands",
    "graph_id",
];

/// Every section in a v5 `.swmap` file, in on-disk order: hot search sections
/// packed contiguously at the front, cold display/geometry sections next, and
/// build-computed startup indexes after.
pub const SECTION_NAMES_V5: &[&str] = &[
    // Hot fixed-size routing sections
    "node_coord",
    "node_flags",
    "first_out",
    "arc_de",
    "edges_hot",
    "edge_climb_q",
    "de_bearing",
    "ways_hot",
    "way_flags",
    "ferries",
    "way_sides",
    "facility_facts",
    "riding_speeds",
    "rider_ways",
    "car_ways",
    // Cold fixed-size metadata, geometry, and strings
    "node_osm",
    "ways_cold",
    "car_signs",
    "edge_geom",
    "geom",
    "geom_ele",
    "str_offsets",
    "str_bytes",
    "meta",
    // Build-computed auxiliary and startup index sections
    "car_exit_points",
    "street_context",
    "context_geom",
    "turn_bans",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "car_turn_bans",
    "car_via_states",
    "car_via_turns",
    "car_via_back",
    "car_via_clones",
    "snap",
    "coverage",
    "coverage_bbox",
    "area",
    "cross_streets",
    "cross_bridges",
    "cross_lights",
    "cross_stops",
    "near_signals",
    "car_ends",
    "car_islands",
    "bike_ends",
    "foot_ends",
    "rider_end_bits",
    "rider_islands",
    "graph_id",
];

/// The sections every search step reads in v4. `sidewinder pin` keeps them in
/// memory, with the answer's and the graph areas, so the first trip in a city
/// doesn't wait on the disks.
pub const SEARCH_SECTIONS: &[&str] = &[
    "node_coord",
    "node_flags",
    "first_out",
    "arc_de",
    "edge_from",
    "edge_to",
    "edge_way",
    "edge_len",
    "edge_climb",
    "de_bearing",
    "ways",
    "ferries",
    "turn_bans",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "near_signals",
    "cross_stops",
    "riding_speeds",
    "facility_facts",
];

/// The sections snapping and every answer read in v4. `sidewinder pin` keeps
/// them in memory too. The route's line and heights (`geom`, `edge_geom`,
/// `geom_ele`) are read a trip at a time so they page in on demand.
pub const ANSWER_SECTIONS: &[&str] = &[
    "snap",
    "cross_streets",
    "str_offsets",
    "str_bytes",
    "street_context",
    "context_geom",
    "cross_bridges",
    "cross_lights",
];

/// The hot search sections pinned for `SWMAP005` graphs. Leaves `ways_cold`,
/// `str_offsets`, `str_bytes`, `edge_geom`, `geom`, `geom_ele`, and `node_osm`
/// unpinned/cold.
pub const SEARCH_SECTIONS_V5: &[&str] = &[
    "node_coord",
    "node_flags",
    "first_out",
    "arc_de",
    "edges_hot",
    "edge_climb_q",
    "de_bearing",
    "ways_hot",
    "ferries",
    "turn_bans",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "near_signals",
    "cross_stops",
    "riding_speeds",
    "facility_facts",
];

/// The hot answer/snapping sections pinned for `SWMAP005` graphs (string tables
/// and cold way fields stay unpinned).
pub const ANSWER_SECTIONS_V5: &[&str] = &["snap", "cross_streets", "street_context", "context_geom", "cross_bridges", "cross_lights"];

/// Pinned search, answer, and areas sections alongside names of any missing sections.
pub type PinnedSet = (Vec<(String, &'static [u8])>, Vec<&'static str>);

/// What `sidewinder pin` keeps in memory: a graph's search and answer sections
/// and its graph areas, mapped, with the names of any the file lacks.
/// Validates `.swmap` (v4 or v5) and `.areas` (including `graph_id` match)
/// before leaking mappings.
pub fn pinned_set(path: &Path) -> Result<PinnedSet> {
    let (secs, magic) = MappedSections::open_any(path, &[MAGIC, MAGIC_V5])?;
    let is_v5 = &magic == MAGIC_V5;
    validate_mapped_sections(&secs, is_v5, true, false).with_context(|| format!("reading {}", path.display()))?;
    let graph_id: [u8; 16] = secs.get("graph_id").and_then(|b| b.try_into().ok()).context("graph has no valid graph_id")?;
    let n_edges = if is_v5 {
        secs.get_pod::<HotEdge>("edges_hot")?.len()
    } else {
        secs.get_pod::<u32>("edge_from")?.len()
    };
    let n_str = secs.get_pod::<u32>("str_offsets")?.len().saturating_sub(1);
    let areas = areas_path(path);
    let area_secs = if areas.exists() {
        let area_secs = MappedSections::open(&areas, AREAS_MAGIC)?;
        validate_areas_sections(&area_secs, &areas, &graph_id, n_edges, n_str, false)?;
        Some(area_secs)
    } else {
        None
    };

    let found = secs.into_leaked();
    let mut set = Vec::new();
    let mut missing = Vec::new();
    let (search_secs, answer_secs) = if is_v5 {
        (SEARCH_SECTIONS_V5, ANSWER_SECTIONS_V5)
    } else {
        (SEARCH_SECTIONS, ANSWER_SECTIONS)
    };
    for name in search_secs.iter().chain(answer_secs) {
        match found.get(*name) {
            Some(s) => set.push((name.to_string(), *s)),
            None => missing.push(*name),
        }
    }
    if let Some(area_secs) = area_secs {
        set.extend(
            area_secs
                .into_leaked()
                .into_iter()
                .filter(|(name, _)| !matches!(name.as_str(), "vibrance" | "graph_id")),
        );
    }
    Ok((set, missing))
}

const CORE_DIGEST_V4: &[&str] = &[
    "node_coord",
    "node_flags",
    "node_osm",
    "edge_from",
    "edge_to",
    "edge_way",
    "edge_len",
    "edge_climb",
    "de_bearing",
    "first_out",
    "arc_de",
    "ways",
    "way_flags",
    "ferries",
    "way_sides",
    "facility_facts",
    "riding_speeds",
    "turn_bans",
    "street_context",
    "context_geom",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "car_ways",
    "car_signs",
    "car_exit_points",
    "car_turn_bans",
    "car_via_states",
    "car_via_turns",
    "car_via_back",
    "car_via_clones",
    "rider_ways",
    "str_offsets",
    "str_bytes",
    "meta",
];

const CORE_DIGEST_V5: &[&str] = &[
    "node_coord",
    "node_flags",
    "node_osm",
    "edges_hot",
    "edge_climb_q",
    "de_bearing",
    "first_out",
    "arc_de",
    "ways_hot",
    "ways_cold",
    "way_flags",
    "ferries",
    "way_sides",
    "facility_facts",
    "riding_speeds",
    "turn_bans",
    "street_context",
    "context_geom",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "car_ways",
    "car_signs",
    "car_exit_points",
    "car_turn_bans",
    "car_via_states",
    "car_via_turns",
    "car_via_back",
    "car_via_clones",
    "rider_ways",
    "str_offsets",
    "str_bytes",
    "meta",
];

/// Computes the canonical 16-byte SHA-256 content digest for a graph's core
/// topology and routing facts.
pub fn compute_graph_id(g: &Graph) -> [u8; 16] {
    compute_graph_id_from_parts(g.is_v5(), &core_digest_parts(g))
}

/// Parses a 32-character hexadecimal `graph_id` into 16 raw bytes.
pub fn parse_graph_id_hex(s: &str) -> Option<[u8; 16]> {
    let bytes = s.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (hex(bytes[i * 2])? << 4) | hex(bytes[i * 2 + 1])?;
    }
    Some(out)
}

fn compute_graph_id_from_parts(is_v5: bool, parts: &[(&str, &[u8])]) -> [u8; 16] {
    let domain: &[u8] = if is_v5 { b"sidewinder:graph_id:v5\0" } else { b"sidewinder:graph_id:v4\0" };
    let full = sha256::chunked_digest(domain, parts);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn core_digest_parts(g: &Graph) -> Vec<(&'static str, &[u8])> {
    let mut parts: Vec<(&'static str, &[u8])> = vec![
        ("node_coord", bytemuck::cast_slice(g.node_coord)),
        ("node_flags", bytemuck::cast_slice(g.node_flags)),
        ("node_osm", bytemuck::cast_slice(g.node_osm)),
    ];
    match g.layout {
        GraphLayout::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            edge_climb,
            ways,
        } => {
            parts.extend_from_slice(&[
                ("edge_from", bytemuck::cast_slice(edge_from)),
                ("edge_to", bytemuck::cast_slice(edge_to)),
                ("edge_way", bytemuck::cast_slice(edge_way)),
                ("edge_len", bytemuck::cast_slice(edge_len)),
                ("edge_climb", bytemuck::cast_slice(edge_climb)),
                ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
                ("first_out", bytemuck::cast_slice(g.first_out)),
                ("arc_de", bytemuck::cast_slice(g.arc_de)),
                ("ways", bytemuck::cast_slice(ways)),
            ]);
        }
        GraphLayout::V5 {
            edges_hot,
            edge_climb_q,
            ways_hot,
            ways_cold,
        } => {
            parts.extend_from_slice(&[
                ("edges_hot", bytemuck::cast_slice(edges_hot)),
                ("edge_climb_q", bytemuck::cast_slice(edge_climb_q)),
                ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
                ("first_out", bytemuck::cast_slice(g.first_out)),
                ("arc_de", bytemuck::cast_slice(g.arc_de)),
                ("ways_hot", bytemuck::cast_slice(ways_hot)),
                ("ways_cold", bytemuck::cast_slice(ways_cold)),
            ]);
        }
    }
    parts.extend_from_slice(&[
        ("way_flags", bytemuck::cast_slice(g.way_flags)),
        ("ferries", bytemuck::cast_slice(g.ferries)),
        ("way_sides", g.way_sides),
        ("facility_facts", bytemuck::cast_slice(g.facility_facts)),
        ("riding_speeds", bytemuck::cast_slice(g.riding_speeds)),
        ("turn_bans", bytemuck::cast_slice(g.turn_bans)),
        ("street_context", bytemuck::cast_slice(g.street_context)),
        ("context_geom", bytemuck::cast_slice(g.context_geom)),
        ("via_states", bytemuck::cast_slice(g.via_states)),
        ("via_turns", bytemuck::cast_slice(g.via_turns)),
        ("via_back", bytemuck::cast_slice(g.via_back)),
        ("via_clones", bytemuck::cast_slice(g.via_clones)),
        ("car_ways", bytemuck::cast_slice(g.car_ways)),
        ("car_signs", bytemuck::cast_slice(g.car_signs)),
        ("car_exit_points", bytemuck::cast_slice(g.car_exits)),
        ("car_turn_bans", bytemuck::cast_slice(g.car_turn_bans)),
        ("car_via_states", bytemuck::cast_slice(g.car_via_states)),
        ("car_via_turns", bytemuck::cast_slice(g.car_via_turns)),
        ("car_via_back", bytemuck::cast_slice(g.car_via_back)),
        ("car_via_clones", bytemuck::cast_slice(g.car_via_clones)),
        ("rider_ways", bytemuck::cast_slice(g.rider_ways)),
        ("str_offsets", bytemuck::cast_slice(g.str_offsets)),
        ("str_bytes", g.str_bytes),
        ("meta", g.meta),
    ]);
    parts
}

/// Sizes of each part of the graph, in bytes.
pub fn section_sizes(g: &Graph) -> Vec<(&'static str, usize)> {
    let mut out: Vec<(&'static str, usize)> = match g.layout {
        GraphLayout::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            edge_climb,
            ways,
        } => vec![
            ("node_coord", std::mem::size_of_val(g.node_coord)),
            ("node_flags", std::mem::size_of_val(g.node_flags)),
            ("node_osm", std::mem::size_of_val(g.node_osm)),
            ("edge_from", std::mem::size_of_val(edge_from)),
            ("edge_to", std::mem::size_of_val(edge_to)),
            ("edge_way", std::mem::size_of_val(edge_way)),
            ("edge_len", std::mem::size_of_val(edge_len)),
            ("edge_geom", std::mem::size_of_val(g.edge_geom)),
            ("geom", std::mem::size_of_val(g.geom)),
            ("edge_climb", std::mem::size_of_val(edge_climb)),
            ("geom_ele", std::mem::size_of_val(g.geom_ele)),
            ("first_out", std::mem::size_of_val(g.first_out)),
            ("arc_de", std::mem::size_of_val(g.arc_de)),
            ("de_bearing", std::mem::size_of_val(g.de_bearing)),
            ("ways", std::mem::size_of_val(ways)),
            ("way_flags", std::mem::size_of_val(g.way_flags)),
            ("ferries", std::mem::size_of_val(g.ferries)),
            ("way_sides", g.way_sides.len()),
            ("str_offsets", std::mem::size_of_val(g.str_offsets)),
            ("str_bytes", g.str_bytes.len()),
            ("meta", g.meta.len()),
            ("turn_bans", std::mem::size_of_val(g.turn_bans)),
            ("facility_facts", std::mem::size_of_val(g.facility_facts)),
            ("riding_speeds", std::mem::size_of_val(g.riding_speeds)),
            ("street_context", std::mem::size_of_val(g.street_context)),
            ("context_geom", std::mem::size_of_val(g.context_geom)),
            ("via_states", std::mem::size_of_val(g.via_states)),
            ("via_turns", std::mem::size_of_val(g.via_turns)),
            ("via_back", std::mem::size_of_val(g.via_back)),
            ("via_clones", std::mem::size_of_val(g.via_clones)),
            ("car_ways", std::mem::size_of_val(g.car_ways)),
            ("car_signs", std::mem::size_of_val(g.car_signs)),
            ("car_exit_points", std::mem::size_of_val(g.car_exits)),
            ("car_turn_bans", std::mem::size_of_val(g.car_turn_bans)),
            ("car_via_states", std::mem::size_of_val(g.car_via_states)),
            ("car_via_turns", std::mem::size_of_val(g.car_via_turns)),
            ("car_via_back", std::mem::size_of_val(g.car_via_back)),
            ("car_via_clones", std::mem::size_of_val(g.car_via_clones)),
            ("rider_ways", std::mem::size_of_val(g.rider_ways)),
        ],
        GraphLayout::V5 {
            edges_hot,
            edge_climb_q,
            ways_hot,
            ways_cold,
        } => vec![
            ("node_coord", std::mem::size_of_val(g.node_coord)),
            ("node_flags", std::mem::size_of_val(g.node_flags)),
            ("first_out", std::mem::size_of_val(g.first_out)),
            ("arc_de", std::mem::size_of_val(g.arc_de)),
            ("edges_hot", std::mem::size_of_val(edges_hot)),
            ("edge_climb_q", std::mem::size_of_val(edge_climb_q)),
            ("de_bearing", std::mem::size_of_val(g.de_bearing)),
            ("ways_hot", std::mem::size_of_val(ways_hot)),
            ("way_flags", std::mem::size_of_val(g.way_flags)),
            ("ferries", std::mem::size_of_val(g.ferries)),
            ("way_sides", g.way_sides.len()),
            ("facility_facts", std::mem::size_of_val(g.facility_facts)),
            ("riding_speeds", std::mem::size_of_val(g.riding_speeds)),
            ("rider_ways", std::mem::size_of_val(g.rider_ways)),
            ("car_ways", std::mem::size_of_val(g.car_ways)),
            ("node_osm", std::mem::size_of_val(g.node_osm)),
            ("ways_cold", std::mem::size_of_val(ways_cold)),
            ("car_signs", std::mem::size_of_val(g.car_signs)),
            ("edge_geom", std::mem::size_of_val(g.edge_geom)),
            ("geom", std::mem::size_of_val(g.geom)),
            ("geom_ele", std::mem::size_of_val(g.geom_ele)),
            ("str_offsets", std::mem::size_of_val(g.str_offsets)),
            ("str_bytes", g.str_bytes.len()),
            ("meta", g.meta.len()),
            ("car_exit_points", std::mem::size_of_val(g.car_exits)),
            ("street_context", std::mem::size_of_val(g.street_context)),
            ("context_geom", std::mem::size_of_val(g.context_geom)),
            ("turn_bans", std::mem::size_of_val(g.turn_bans)),
            ("via_states", std::mem::size_of_val(g.via_states)),
            ("via_turns", std::mem::size_of_val(g.via_turns)),
            ("via_back", std::mem::size_of_val(g.via_back)),
            ("via_clones", std::mem::size_of_val(g.via_clones)),
            ("car_turn_bans", std::mem::size_of_val(g.car_turn_bans)),
            ("car_via_states", std::mem::size_of_val(g.car_via_states)),
            ("car_via_turns", std::mem::size_of_val(g.car_via_turns)),
            ("car_via_back", std::mem::size_of_val(g.car_via_back)),
            ("car_via_clones", std::mem::size_of_val(g.car_via_clones)),
        ],
    };
    out.push(("snap", g.snap.len()));
    out.extend(startup_sections(g).into_iter().map(|(n, b)| (n, b.len())));
    out.push(("graph_id", g.graph_id.len()));
    out
}

pub(super) fn startup_sections(g: &Graph) -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("coverage", bytemuck::cast_slice(g.coverage)),
        ("coverage_bbox", bytemuck::cast_slice(g.coverage_bbox)),
        ("area", bytemuck::cast_slice(g.area)),
        ("cross_streets", bytemuck::cast_slice(g.cross_streets)),
        ("cross_bridges", bytemuck::cast_slice(g.cross_bridges)),
        ("cross_lights", bytemuck::cast_slice(g.cross_lights)),
        ("cross_stops", bytemuck::cast_slice(g.cross_stops)),
        ("near_signals", bytemuck::cast_slice(g.near_signals)),
        ("car_ends", bytemuck::cast_slice(g.car_ends)),
        ("car_islands", bytemuck::cast_slice(g.car_islands)),
        ("bike_ends", bytemuck::cast_slice(g.bike_ends)),
        ("foot_ends", bytemuck::cast_slice(g.foot_ends)),
        ("rider_end_bits", bytemuck::cast_slice(g.rider_end_bits)),
        ("rider_islands", bytemuck::cast_slice(g.rider_islands)),
    ]
}

/// Saves a graph in its current format (`SWMAP004` or `SWMAP005`).
pub fn save(g: &Graph, path: &Path) -> Result<u64> {
    if g.is_v5() { save_v5(g, path) } else { save_v4(g, path) }
}

struct OwnedV4 {
    from: Vec<u32>,
    to: Vec<u32>,
    way: Vec<u32>,
    len: Vec<f32>,
    climb: Vec<Climb>,
    ways: Vec<WayInfo>,
}

struct OwnedV5 {
    edges_hot: Vec<HotEdge>,
    edge_climb_q: Vec<Climb8>,
    ways_hot: Vec<HotWay>,
    ways_cold: Vec<ColdWay>,
}

/// Summary returned by [`upgrade_v5`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpgradeResult {
    pub bytes: u64,
    pub old_graph_id: [u8; 16],
    pub new_graph_id: [u8; 16],
    pub n_edges: usize,
    pub n_strings: usize,
}

struct WayDefaults {
    flags: Vec<u32>,
    sides: Vec<u8>,
}

impl WayDefaults {
    fn new(has_flags: bool, has_sides: bool, n_ways: usize) -> Self {
        Self {
            flags: if has_flags { Vec::new() } else { vec![0u32; n_ways] },
            sides: if has_sides { Vec::new() } else { vec![0u8; n_ways] },
        }
    }

    fn flags_bytes<'a>(&'a self, existing: &'a [u32], n_ways: usize) -> &'a [u8] {
        if existing.len() == n_ways {
            bytemuck::cast_slice(existing)
        } else {
            bytemuck::cast_slice(&self.flags)
        }
    }

    fn sides_bytes<'a>(&'a self, existing: &'a [u8], n_ways: usize) -> &'a [u8] {
        if existing.len() == n_ways { existing } else { &self.sides }
    }
}

fn save_meta_bytes(g: &Graph, format: u32) -> Result<Vec<u8>> {
    let mut meta = g.meta();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    meta["format"] = serde_json::json!(format);
    meta["crossing_grids"] = serde_json::json!(crate::crossings::GRIDS);
    meta["near_signals"] = serde_json::json!({"radius": crate::cost::SIGNAL_RADIUS_M, "rules": crate::cost::SIGNAL_RULES});
    Ok(serde_json::to_vec(&meta)?)
}

fn collect_digest_parts<'n, 'a>(names: &[&'n str], secs: &[(&str, &'a [u8])]) -> Result<Vec<(&'n str, &'a [u8])>> {
    names
        .iter()
        .map(|&name| {
            secs.iter()
                .find(|s| s.0 == name)
                .map(|s| (name, s.1))
                .with_context(|| format!("missing core digest section {name}"))
        })
        .collect()
}

struct StartupSectionsOwned {
    snap_index: Vec<u32>,
    coverage_rows: Vec<[i32; 3]>,
    coverage_bounds: [[i32; 4]; 1],
    crossings: crate::crossings::Index,
    near_signals: Vec<u32>,
    rider_words: usize,
    empty_bits: Vec<u32>,
    empty_islands: Vec<u32>,
}

impl StartupSectionsOwned {
    fn compute(g: &Graph) -> Self {
        let snap_index = if g.snap.is_empty() { crate::snap::build_index(g) } else { Vec::new() };
        let (bbox, coverage_rows) = if g.coverage_bbox.is_empty() {
            crate::coverage::cells(g.node_coord)
        } else {
            (g.coverage_bbox[0], g.coverage.to_vec())
        };
        let crossings = crate::crossings::Index::from_graph(g);
        let near_signals = crate::cost::signals_within(g, crate::cost::SIGNAL_RADIUS_M);
        let rider_words = g.n_edges().div_ceil(32) * 2;
        let empty_bits = if g.rider_end_bits.len() != rider_words {
            vec![0u32; rider_words]
        } else {
            Vec::new()
        };
        let empty_islands = if g.rider_islands.len() != rider_words {
            vec![0u32; rider_words]
        } else {
            Vec::new()
        };
        Self {
            snap_index,
            coverage_rows,
            coverage_bounds: [bbox],
            crossings,
            near_signals,
            rider_words,
            empty_bits,
            empty_islands,
        }
    }

    fn push_into<'a>(&'a self, g: &'a Graph, graph_id: &'a [u8; 16], secs: &mut Vec<(&'static str, &'a [u8])>) {
        secs.push(("snap", if g.snap.is_empty() { bytemuck::cast_slice(&self.snap_index) } else { g.snap }));
        secs.extend([
            ("coverage", bytemuck::cast_slice(&self.coverage_rows)),
            ("coverage_bbox", bytemuck::cast_slice(&self.coverage_bounds)),
            ("area", bytemuck::cast_slice(g.area)),
        ]);
        for (name, list) in ["cross_streets", "cross_bridges", "cross_lights"].into_iter().zip(self.crossings.lists()) {
            secs.push((name, bytemuck::cast_slice(list)));
        }
        secs.push(("cross_stops", bytemuck::cast_slice(self.crossings.stops())));
        secs.push(("near_signals", bytemuck::cast_slice(&self.near_signals)));
        secs.push(("car_ends", bytemuck::cast_slice(g.car_ends)));
        secs.push(("car_islands", bytemuck::cast_slice(g.car_islands)));
        secs.push(("bike_ends", bytemuck::cast_slice(g.bike_ends)));
        secs.push(("foot_ends", bytemuck::cast_slice(g.foot_ends)));
        secs.push((
            "rider_end_bits",
            if g.rider_end_bits.len() == self.rider_words {
                bytemuck::cast_slice(g.rider_end_bits)
            } else {
                bytemuck::cast_slice(&self.empty_bits)
            },
        ));
        secs.push((
            "rider_islands",
            if g.rider_islands.len() == self.rider_words {
                bytemuck::cast_slice(g.rider_islands)
            } else {
                bytemuck::cast_slice(&self.empty_islands)
            },
        ));
        secs.push(("graph_id", graph_id));
    }
}

/// Saves any loaded or in-memory graph in `SWMAP004` format.
pub fn save_v4(g: &Graph, path: &Path) -> Result<u64> {
    let n_ways = g.n_ways();
    let owned_v4 = match g.layout {
        GraphLayout::V4 { .. } => None,
        GraphLayout::V5 {
            edges_hot,
            edge_climb_q,
            ways_hot,
            ways_cold,
        } => Some(OwnedV4 {
            from: edges_hot.iter().map(|e| e.from).collect(),
            to: edges_hot.iter().map(|e| e.to).collect(),
            way: edges_hot.iter().map(|e| e.way).collect(),
            len: edges_hot.iter().map(|e| e.len).collect(),
            climb: edge_climb_q.iter().map(|c| c.to_climb()).collect(),
            ways: ways_hot.iter().zip(ways_cold).map(|(h, c)| h.to_way_info(*c)).collect(),
        }),
    };
    let (ef, et, ew, el, ec, ways) = match (&g.layout, &owned_v4) {
        (
            GraphLayout::V4 {
                edge_from,
                edge_to,
                edge_way,
                edge_len,
                edge_climb,
                ways,
            },
            _,
        ) => (*edge_from, *edge_to, *edge_way, *edge_len, *edge_climb, *ways),
        (_, Some(o)) => (
            o.from.as_slice(),
            o.to.as_slice(),
            o.way.as_slice(),
            o.len.as_slice(),
            o.climb.as_slice(),
            o.ways.as_slice(),
        ),
        _ => unreachable!(),
    };
    let way_defaults = WayDefaults::new(g.way_flags.len() == n_ways, g.way_sides.len() == n_ways, n_ways);
    let way_flags_bytes = way_defaults.flags_bytes(g.way_flags, n_ways);
    let way_sides_bytes = way_defaults.sides_bytes(g.way_sides, n_ways);
    let meta = save_meta_bytes(g, FORMAT)?;

    let mut secs: Vec<(&'static str, &[u8])> = vec![
        ("node_coord", bytemuck::cast_slice(g.node_coord)),
        ("node_flags", bytemuck::cast_slice(g.node_flags)),
        ("node_osm", bytemuck::cast_slice(g.node_osm)),
        ("edge_from", bytemuck::cast_slice(ef)),
        ("edge_to", bytemuck::cast_slice(et)),
        ("edge_way", bytemuck::cast_slice(ew)),
        ("edge_len", bytemuck::cast_slice(el)),
        ("edge_geom", bytemuck::cast_slice(g.edge_geom)),
        ("geom", bytemuck::cast_slice(g.geom)),
        ("edge_climb", bytemuck::cast_slice(ec)),
        ("geom_ele", bytemuck::cast_slice(g.geom_ele)),
        ("first_out", bytemuck::cast_slice(g.first_out)),
        ("arc_de", bytemuck::cast_slice(g.arc_de)),
        ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
        ("ways", bytemuck::cast_slice(ways)),
        ("way_flags", way_flags_bytes),
        ("ferries", bytemuck::cast_slice(g.ferries)),
        ("way_sides", way_sides_bytes),
        ("str_offsets", bytemuck::cast_slice(g.str_offsets)),
        ("str_bytes", g.str_bytes),
        ("meta", &meta),
        ("turn_bans", bytemuck::cast_slice(g.turn_bans)),
        ("facility_facts", bytemuck::cast_slice(g.facility_facts)),
        ("riding_speeds", bytemuck::cast_slice(g.riding_speeds)),
        ("street_context", bytemuck::cast_slice(g.street_context)),
        ("context_geom", bytemuck::cast_slice(g.context_geom)),
        ("via_states", bytemuck::cast_slice(g.via_states)),
        ("via_turns", bytemuck::cast_slice(g.via_turns)),
        ("via_back", bytemuck::cast_slice(g.via_back)),
        ("via_clones", bytemuck::cast_slice(g.via_clones)),
        ("car_ways", bytemuck::cast_slice(g.car_ways)),
        ("car_signs", bytemuck::cast_slice(g.car_signs)),
        ("car_exit_points", bytemuck::cast_slice(g.car_exits)),
        ("car_turn_bans", bytemuck::cast_slice(g.car_turn_bans)),
        ("car_via_states", bytemuck::cast_slice(g.car_via_states)),
        ("car_via_turns", bytemuck::cast_slice(g.car_via_turns)),
        ("car_via_back", bytemuck::cast_slice(g.car_via_back)),
        ("car_via_clones", bytemuck::cast_slice(g.car_via_clones)),
        ("rider_ways", bytemuck::cast_slice(g.rider_ways)),
    ];
    let digest_parts = collect_digest_parts(CORE_DIGEST_V4, &secs)?;
    let graph_id = compute_graph_id_from_parts(false, &digest_parts);
    let startup = StartupSectionsOwned::compute(g);
    startup.push_into(g, &graph_id, &mut secs);
    debug_assert_eq!(secs.iter().map(|s| s.0).collect::<Vec<_>>(), SECTION_NAMES);
    sections::write_atomic(path, MAGIC, &secs)
}

/// Saves any loaded or in-memory graph in `SWMAP005` hot/cold format.
pub fn save_v5(g: &Graph, path: &Path) -> Result<u64> {
    let n_edges = g.n_edges();
    let n_ways = g.n_ways();
    let owned_v5 = match g.layout {
        GraphLayout::V5 { .. } => None,
        GraphLayout::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            edge_climb,
            ways,
        } => {
            let edges_hot: Vec<HotEdge> = (0..n_edges)
                .map(|e| HotEdge {
                    from: edge_from[e],
                    to: edge_to[e],
                    way: edge_way[e],
                    len: edge_len[e],
                })
                .collect();
            let edge_climb_q: Vec<Climb8> = edge_climb.iter().map(|&c| Climb8::from_climb(c)).collect();
            let mut ways_hot = Vec::with_capacity(n_ways);
            let mut ways_cold = Vec::with_capacity(n_ways);
            for w in ways {
                let (h, c) = split_way(w, g.str_offsets, g.str_bytes);
                ways_hot.push(h);
                ways_cold.push(c);
            }
            Some(OwnedV5 {
                edges_hot,
                edge_climb_q,
                ways_hot,
                ways_cold,
            })
        }
    };
    let (edges_hot, edge_climb_q, ways_hot, ways_cold) = match (&g.layout, &owned_v5) {
        (
            GraphLayout::V5 {
                edges_hot,
                edge_climb_q,
                ways_hot,
                ways_cold,
            },
            _,
        ) => (*edges_hot, *edge_climb_q, *ways_hot, *ways_cold),
        (_, Some(o)) => (o.edges_hot.as_slice(), o.edge_climb_q.as_slice(), o.ways_hot.as_slice(), o.ways_cold.as_slice()),
        _ => unreachable!(),
    };
    let way_defaults = WayDefaults::new(g.way_flags.len() == n_ways, g.way_sides.len() == n_ways, n_ways);
    let way_flags_bytes = way_defaults.flags_bytes(g.way_flags, n_ways);
    let way_sides_bytes = way_defaults.sides_bytes(g.way_sides, n_ways);
    let meta = save_meta_bytes(g, FORMAT_V5)?;

    let mut secs: Vec<(&'static str, &[u8])> = vec![
        ("node_coord", bytemuck::cast_slice(g.node_coord)),
        ("node_flags", bytemuck::cast_slice(g.node_flags)),
        ("first_out", bytemuck::cast_slice(g.first_out)),
        ("arc_de", bytemuck::cast_slice(g.arc_de)),
        ("edges_hot", bytemuck::cast_slice(edges_hot)),
        ("edge_climb_q", bytemuck::cast_slice(edge_climb_q)),
        ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
        ("ways_hot", bytemuck::cast_slice(ways_hot)),
        ("way_flags", way_flags_bytes),
        ("ferries", bytemuck::cast_slice(g.ferries)),
        ("way_sides", way_sides_bytes),
        ("facility_facts", bytemuck::cast_slice(g.facility_facts)),
        ("riding_speeds", bytemuck::cast_slice(g.riding_speeds)),
        ("rider_ways", bytemuck::cast_slice(g.rider_ways)),
        ("car_ways", bytemuck::cast_slice(g.car_ways)),
        ("node_osm", bytemuck::cast_slice(g.node_osm)),
        ("ways_cold", bytemuck::cast_slice(ways_cold)),
        ("car_signs", bytemuck::cast_slice(g.car_signs)),
        ("edge_geom", bytemuck::cast_slice(g.edge_geom)),
        ("geom", bytemuck::cast_slice(g.geom)),
        ("geom_ele", bytemuck::cast_slice(g.geom_ele)),
        ("str_offsets", bytemuck::cast_slice(g.str_offsets)),
        ("str_bytes", g.str_bytes),
        ("meta", &meta),
        ("car_exit_points", bytemuck::cast_slice(g.car_exits)),
        ("street_context", bytemuck::cast_slice(g.street_context)),
        ("context_geom", bytemuck::cast_slice(g.context_geom)),
        ("turn_bans", bytemuck::cast_slice(g.turn_bans)),
        ("via_states", bytemuck::cast_slice(g.via_states)),
        ("via_turns", bytemuck::cast_slice(g.via_turns)),
        ("via_back", bytemuck::cast_slice(g.via_back)),
        ("via_clones", bytemuck::cast_slice(g.via_clones)),
        ("car_turn_bans", bytemuck::cast_slice(g.car_turn_bans)),
        ("car_via_states", bytemuck::cast_slice(g.car_via_states)),
        ("car_via_turns", bytemuck::cast_slice(g.car_via_turns)),
        ("car_via_back", bytemuck::cast_slice(g.car_via_back)),
        ("car_via_clones", bytemuck::cast_slice(g.car_via_clones)),
    ];
    let digest_parts = collect_digest_parts(CORE_DIGEST_V5, &secs)?;
    let graph_id = compute_graph_id_from_parts(true, &digest_parts);
    let startup = StartupSectionsOwned::compute(g);
    startup.push_into(g, &graph_id, &mut secs);
    debug_assert_eq!(secs.iter().map(|s| s.0).collect::<Vec<_>>(), SECTION_NAMES_V5);
    sections::write_atomic(path, MAGIC_V5, &secs)
}

/// Converts an existing `SWMAP004` (or `SWMAP005`) file on disk to `SWMAP005`
/// without recomputing geometry, elevation, snapping, crossings, or connectivity.
///
/// Writes to a unique sibling temp file, unmaps `src`, and atomically renames
/// into `dst` so in-place replacement (`src` and `dst` on the same inode) is
/// safe and free of `SIGBUS`.
pub fn upgrade_v5(src: &Path, dst: &Path) -> Result<UpgradeResult> {
    let (secs, magic) = MappedSections::open_any(src, &[MAGIC, MAGIC_V5])?;
    let is_v5 = &magic == MAGIC_V5;
    validate_mapped_sections(&secs, is_v5, true, true).with_context(|| format!("reading {}", src.display()))?;
    let old_id: [u8; 16] = secs.get("graph_id").and_then(|b| b.try_into().ok()).context("graph has no graph_id")?;

    let (staged, bytes, new_id, n_edges, n_strings) = {
        let str_offsets: &[u32] = secs.get_pod("str_offsets")?;
        let str_bytes: &[u8] = secs.get("str_bytes").context("graph has no str_bytes")?;
        let n_strings = str_offsets.len().saturating_sub(1);

        let owned: Option<OwnedV5> = if is_v5 {
            None
        } else {
            let ef: &[u32] = secs.get_pod("edge_from")?;
            let et: &[u32] = secs.get_pod("edge_to")?;
            let ew: &[u32] = secs.get_pod("edge_way")?;
            let el: &[f32] = secs.get_pod("edge_len")?;
            let ec: &[Climb] = secs.get_pod("edge_climb")?;
            let ways: &[WayInfo] = secs.get_pod("ways")?;
            let ne = ef.len();
            let nw = ways.len();
            let edges_hot = (0..ne)
                .map(|e| HotEdge {
                    from: ef[e],
                    to: et[e],
                    way: ew[e],
                    len: el[e],
                })
                .collect::<Vec<_>>();
            let edge_climb_q = ec.iter().map(|&c| Climb8::from_climb(c)).collect::<Vec<_>>();
            let mut ways_hot = Vec::with_capacity(nw);
            let mut ways_cold = Vec::with_capacity(nw);
            for w in ways {
                let (h, c) = split_way(w, str_offsets, str_bytes);
                ways_hot.push(h);
                ways_cold.push(c);
            }
            Some(OwnedV5 {
                edges_hot,
                edge_climb_q,
                ways_hot,
                ways_cold,
            })
        };
        let (edges_hot, edge_climb_q, ways_hot, ways_cold) = match &owned {
            Some(o) => (o.edges_hot.as_slice(), o.edge_climb_q.as_slice(), o.ways_hot.as_slice(), o.ways_cold.as_slice()),
            None => (
                secs.get_pod::<HotEdge>("edges_hot")?,
                secs.get_pod::<Climb8>("edge_climb_q")?,
                secs.get_pod::<HotWay>("ways_hot")?,
                secs.get_pod::<ColdWay>("ways_cold")?,
            ),
        };
        let n_edges = edges_hot.len();
        let n_ways = ways_hot.len();

        let mut meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("graph has no meta")?).context("parsing source graph meta JSON")?;
        ensure!(meta.is_object(), "source graph meta JSON must be an object");
        meta["format"] = serde_json::json!(FORMAT_V5);
        let meta = serde_json::to_vec(&meta)?;

        let has_flags = secs.get("way_flags").is_some_and(|b| b.len() == n_ways * 4);
        let has_sides = secs.get("way_sides").is_some_and(|b| b.len() == n_ways);
        let way_defaults = WayDefaults::new(has_flags, has_sides, n_ways);
        let rider_words = n_edges.div_ceil(32) * 2;
        let empty_bits = if secs.get("rider_end_bits").map_or(0, |b| b.len()) != rider_words * 4 {
            vec![0u32; rider_words]
        } else {
            Vec::new()
        };
        let empty_islands = if secs.get("rider_islands").map_or(0, |b| b.len()) != rider_words * 4 {
            vec![0u32; rider_words]
        } else {
            Vec::new()
        };

        let get_opt = |name: &str| secs.get(name).unwrap_or(&[]);
        let mut out_secs: Vec<(&str, &[u8])> = Vec::with_capacity(SECTION_NAMES_V5.len());
        for &name in SECTION_NAMES_V5 {
            let bytes: &[u8] = match name {
                "edges_hot" => bytemuck::cast_slice(edges_hot),
                "edge_climb_q" => bytemuck::cast_slice(edge_climb_q),
                "ways_hot" => bytemuck::cast_slice(ways_hot),
                "ways_cold" => bytemuck::cast_slice(ways_cold),
                "meta" => &meta,
                "way_flags" => {
                    if !has_flags {
                        bytemuck::cast_slice(&way_defaults.flags)
                    } else {
                        get_opt(name)
                    }
                }
                "way_sides" => {
                    if !has_sides {
                        &way_defaults.sides
                    } else {
                        get_opt(name)
                    }
                }
                "rider_end_bits" => {
                    if !empty_bits.is_empty() {
                        bytemuck::cast_slice(&empty_bits)
                    } else {
                        get_opt(name)
                    }
                }
                "rider_islands" => {
                    if !empty_islands.is_empty() {
                        bytemuck::cast_slice(&empty_islands)
                    } else {
                        get_opt(name)
                    }
                }
                "graph_id" => &[],
                _ => get_opt(name),
            };
            out_secs.push((name, bytes));
        }
        let digest_parts = collect_digest_parts(CORE_DIGEST_V5, &out_secs)?;
        let new_id = compute_graph_id_from_parts(true, &digest_parts);
        out_secs.iter_mut().find(|s| s.0 == "graph_id").context("missing graph_id section")?.1 = &new_id;
        debug_assert_eq!(out_secs.iter().map(|s| s.0).collect::<Vec<_>>(), SECTION_NAMES_V5);

        let (staged, bytes) = sections::write_staged(dst, MAGIC_V5, &out_secs)?;
        (staged, bytes, new_id, n_edges, n_strings)
    };
    drop(secs);
    staged.commit(dst)?;
    Ok(UpgradeResult {
        bytes,
        old_graph_id: old_id,
        new_graph_id: new_id,
        n_edges,
        n_strings,
    })
}

/// Seconds since 1970 as "2026-10-12T20:21:02Z".
pub fn iso8601(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}
