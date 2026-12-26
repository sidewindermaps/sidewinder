//! The routing graph: junctions, the stretches of way between them, and what
//! each stretch is.
//!
//! Everything is a flat array of plain numbers, written to one file (`.swmap`,
//! magic `SWMAP004` / `SWMAP005`) and read back by memory-mapping it: loading is
//! instant, and a server holds only the pages its routes touch. A stretch
//! ("edge") runs between two junctions ("nodes") and can be travelled both
//! ways: direction `de = edge * 2` goes from `edge_from` to `edge_to`,
//! `edge * 2 + 1` back. Whether a bike may go that way is the cost model's
//! business, not the graph's.

pub use crate::geo::{bearing, haversine, point_along, to_deg};
use crate::kinds::{Climb, RoadClass};
use crate::sha256;
use std::sync::{Arc, Mutex, OnceLock};

mod areas;
mod character;
mod load;
mod sections;
mod types;

pub use areas::{
    AREA_BUSY, AREA_PARK, AREA_SIGHT, AREA_SIGHT_SHIFT, AREA_VIBRANT, AREA_VIBRANT_EXPLORE, AREAS_FORMAT, AREAS_MAGIC, AreasPayload, PathName, SIGHT_GRADES,
    SIGHT_KINDS, SIGHT_MIN_SCORE, SIGHT_REACH_M, Sight, VIBRANCE_CODE_SCALE, areas_path, grade_of_score, read_graph_id, restamp_areas, save_areas,
    save_areas_for, save_areas_with_parks, save_areas_with_sights, save_areas_with_vibrance, sight_grade, vibrance_code, vibrance_count,
};
pub use character::{
    CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT, CHAR_CHANNEL_NAMES, CHAR_CHANNELS, CHAR_FORMAT, CHAR_MAGIC, ChannelMeta,
    CharacterData, CharacterPayload, MAX_CHAR_CHANNELS, RESERVED_CHANNEL_NAMES, ValidatedCharacter, build_rank_dir, builtin_channel_index, char_path,
    compute_char_id, compute_char_id_with_tod, is_valid_channel_name, pack_sparse_nibbles, pack_tod_periods, restamp_character, save_character,
    save_character_for, validate_channel_name, validate_channels, validate_character_sections,
};
pub use load::{from_bytes, from_bytes_partial, load, load_verified};
pub use sections::{
    ANSWER_SECTIONS, ANSWER_SECTIONS_V5, FORMAT, FORMAT_V5, MAGIC, MAGIC_V5, PinnedSet, SEARCH_SECTIONS, SEARCH_SECTIONS_V5, SECTION_NAMES, SECTION_NAMES_V5,
    UpgradeResult, compute_graph_id, iso8601, parse_graph_id_hex, pinned_set, save, save_v4, save_v5, section_sizes, upgrade_v5,
};
pub use types::{
    ColdWay, FOOT_BWD, FOOT_FWD, FacilityFacts, FerryInfo, GraphLayout, HW_HAS_NAME, HW_ROUGH, HotEdge, HotWay, NO_WIDTH, NONE, NearbyStops, RidingSpeed, Side,
    W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_BRIDGE, W_FERRY, W_FOOT, W_ROUNDABOUT, W_TUNNEL, W2_AREA, W2_CONDITIONAL, W2_CROSSING, W2_CROSSING_MARKED,
    W2_CROSSING_SIGNALS, W2_CROSSING_UNMARKED, W2_LIT, W2_SIDEWALK, W3_ALLEY, W3_CLOSED, W3_FOOTWAY, W3_LEFT_HAND, W3_PEDESTRIAN, W3_PRIVATE, W3_WRONG_BWD,
    W3_WRONG_FWD, WF_BUS_BIKE, WF_CAR_FREE, WayInfo, split_way, str_at,
};

pub struct Graph {
    /// Canonical 16-byte SHA-256 content digest identifying this graph across
    /// all v4 sidecars (`.areas`, `.hier`, `.hier.<hash>`, `.transit`).
    pub graph_id: [u8; 16],

    pub car_ways: &'static [crate::car::CarWay],
    pub car_signs: &'static [crate::car::CarSign],
    pub car_exits: &'static [crate::car::CarExit],
    /// Geometry exits indexed by stretch, initialized on the first departure.
    pub car_exit_index: OnceLock<Vec<usize>>,
    pub car_turn_bans: &'static [[u32; 2]],
    pub car_via_states: &'static [u32],
    pub car_via_turns: &'static [[u32; 3]],
    pub car_via_back: &'static [[u32; 2]],
    pub car_via_clones: &'static [[u32; 2]],
    pub car_ends: &'static [[u32; 2]],
    pub car_islands: &'static [u32],

    /// Private streets for riders: each street's opened rider facts, sorted by
    /// way; the bike's and the walker's ends-only areas, sparse [stretch, area]
    /// sorted by stretch; a bit per stretch that is ends-only (bikes', then
    /// walkers'); and a bit per stretch on an island of the opened network.
    pub rider_ways: &'static [crate::rider_ends::RiderWay],
    pub bike_ends: &'static [[u32; 2]],
    pub foot_ends: &'static [[u32; 2]],
    pub rider_end_bits: &'static [u32],
    pub rider_islands: &'static [u32],
    /// A bit per stretch in a bike area (`bike_ends`), worked out on first use.
    pub rider_area_bits: OnceLock<Vec<u32>>,

    /// Always true for v4 graphs (retained for health compatibility).
    pub car_roads: bool,
    /// Startup indexes. Coverage bounds are exact junction bounds in OSM units.
    pub coverage: &'static [[i32; 3]],
    pub coverage_bbox: &'static [[i32; 4]],
    pub area: &'static [[i32; 3]],
    pub cross_streets: &'static [crate::crossings::Piece],
    pub cross_bridges: &'static [crate::crossings::Piece],
    pub cross_lights: &'static [crate::crossings::Piece],
    pub cross_stops: &'static [crate::crossings::Piece],
    /// A bit per junction: a signal within `cost::SIGNAL_RADIUS_M`.
    pub near_signals: &'static [u32],
    pub node_coord: &'static [[i32; 2]],
    /// Per-junction flags (low 16 bits = `kinds::N_*`, high 16 bits spare in v4/v5).
    pub node_flags: &'static [u32],
    pub node_osm: &'static [i64],
    /// Format-specific per-stretch and per-way arrays (`SWMAP004` or `SWMAP005`).
    pub layout: GraphLayout,
    pub edge_geom: &'static [u32],
    pub geom: &'static [[i32; 2]],
    /// Elevation at each line point, decimetres (`i16::MIN` where unknown).
    pub geom_ele: &'static [i16],
    pub first_out: &'static [u32],
    pub arc_de: &'static [u32],
    /// Banned bike turns, sorted by (arrival direction, departure direction).
    pub turn_bans: &'static [[u32; 2]],
    /// Optional sequence restrictions: extra direction -> original, forward
    /// overrides, reverse arrivals, and copies indexed by original direction.
    pub via_states: &'static [u32],
    pub via_turns: &'static [[u32; 3]],
    pub via_back: &'static [[u32; 2]],
    pub via_clones: &'static [[u32; 2]],
    /// Per direction: the bearing leaving its start and arriving at its end,
    /// in hundredths of a degree (0 north, 9000 east), judged over 10 m.
    pub de_bearing: &'static [[u16; 2]],
    /// Dense extended way flags (32 spare bits per way in v4/v5; all zero for now).
    pub way_flags: &'static [u32],
    /// Explicit ferry durations and whole-way lengths, sorted by `way`.
    pub ferries: &'static [FerryInfo],
    /// Dense way_sides section, one u8 per way in final graph order.
    /// Bits 0-1: left, 2-3: right, relative to the way as drawn in OSM.
    /// Each side: 0 unknown, 1 attached, 2 absent/separate, 3 reserved.
    /// Bits 4-7 are zero; any set makes the whole byte unknown to this reader.
    pub way_sides: &'static [u8],
    pub facility_facts: &'static [FacilityFacts],
    pub riding_speeds: &'static [RidingSpeed],
    /// Whole ordinary stretches split only to connect a private service road.
    pub street_context: &'static [[u32; 3]],
    /// A bit per stretch present in `street_context`, built lazily on first lookup
    /// so non-split stretches skip the binary search in O(1).
    #[doc(hidden)]
    pub street_context_bits: OnceLock<Vec<u32>>,
    pub context_geom: &'static [[i32; 2]],
    pub str_offsets: &'static [u32],
    pub str_bytes: &'static [u8],
    /// What the graph was built from, as JSON: format, built_at, OSM data as of, elevation.
    pub meta: &'static [u8],
    /// The snapping index (`snap::build_index`), as the file keeps it; empty
    /// for a graph built in memory, which works it out when asked.
    pub snap: &'static [u8],
    /// Each stretch's graph areas (`AREA_BUSY`, `AREA_PARK`, `AREA_VIBRANT`,
    /// `AREA_VIBRANT_EXPLORE`, and the sight grade `AREA_SIGHT`), from the
    /// `.areas` file beside the graph; empty when there's none.
    pub edge_area: &'static [u8],
    /// Cached 32-char hex SHA-256 prefix (first 16 bytes) of `edge_area`, keyed
    /// by `(ptr, len)` so replacing `edge_area` directly never serves a stale digest.
    #[doc(hidden)]
    pub edge_area_hash_cache: OnceLock<(usize, usize, String)>,
    /// Unnamed paths' streets, by stretch (sorted), from the same file.
    pub path_names: &'static [PathName],
    pub parks: Option<Arc<crate::parks::Parks>>,
    /// The sights worth a detour (detourScore 4 or more) the areas file was
    /// made with; empty without them.
    pub sights: &'static [Sight],
    /// Optional street-character sidecar (`.swmap.char`, `SWCHAR01`), loaded
    /// automatically beside the graph when present.
    pub character: Option<CharacterData>,

    /// Per-graph caches for `cost::nearby_signals` and `cost::nearby_stops`
    /// (eliminates process-global raw-pointer caches and cross-region stalls).
    #[doc(hidden)]
    pub default_nearby_signals: OnceLock<Arc<Vec<u32>>>,
    #[doc(hidden)]
    pub custom_nearby_signals: Mutex<Vec<(u32, Arc<Vec<u32>>)>>,
    #[doc(hidden)]
    pub default_nearby_stops: OnceLock<NearbyStops>,
    #[doc(hidden)]
    pub custom_nearby_stops: Mutex<Vec<(u32, NearbyStops)>>,
    /// Whether `mincore(2)` reliably reports residency for this graph's `.swmap`
    /// mapping (`false` on Linux >= 5.0 for unowned read-only mappings).
    #[doc(hidden)]
    pub mincore_reliable: bool,
}

impl Clone for Graph {
    fn clone(&self) -> Self {
        Self {
            graph_id: self.graph_id,
            car_ways: self.car_ways,
            car_signs: self.car_signs,
            car_exits: self.car_exits,
            car_exit_index: OnceLock::new(),
            car_turn_bans: self.car_turn_bans,
            car_via_states: self.car_via_states,
            car_via_turns: self.car_via_turns,
            car_via_back: self.car_via_back,
            car_via_clones: self.car_via_clones,
            car_ends: self.car_ends,
            car_islands: self.car_islands,
            rider_ways: self.rider_ways,
            bike_ends: self.bike_ends,
            foot_ends: self.foot_ends,
            rider_end_bits: self.rider_end_bits,
            rider_islands: self.rider_islands,
            rider_area_bits: OnceLock::new(),
            car_roads: self.car_roads,
            coverage: self.coverage,
            coverage_bbox: self.coverage_bbox,
            area: self.area,
            cross_streets: self.cross_streets,
            cross_bridges: self.cross_bridges,
            cross_lights: self.cross_lights,
            cross_stops: self.cross_stops,
            near_signals: self.near_signals,
            node_coord: self.node_coord,
            node_flags: self.node_flags,
            node_osm: self.node_osm,
            layout: self.layout,
            edge_geom: self.edge_geom,
            geom: self.geom,
            geom_ele: self.geom_ele,
            first_out: self.first_out,
            arc_de: self.arc_de,
            turn_bans: self.turn_bans,
            via_states: self.via_states,
            via_turns: self.via_turns,
            via_back: self.via_back,
            via_clones: self.via_clones,
            de_bearing: self.de_bearing,
            way_flags: self.way_flags,
            ferries: self.ferries,
            way_sides: self.way_sides,
            facility_facts: self.facility_facts,
            riding_speeds: self.riding_speeds,
            street_context: self.street_context,
            street_context_bits: OnceLock::new(),
            context_geom: self.context_geom,
            str_offsets: self.str_offsets,
            str_bytes: self.str_bytes,
            meta: self.meta,
            snap: self.snap,
            edge_area: self.edge_area,
            edge_area_hash_cache: OnceLock::new(),
            path_names: self.path_names,
            parks: self.parks.clone(),
            sights: self.sights,
            character: self.character.clone(),
            default_nearby_signals: OnceLock::new(),
            custom_nearby_signals: Mutex::new(Vec::new()),
            default_nearby_stops: OnceLock::new(),
            custom_nearby_stops: Mutex::new(Vec::new()),
            mincore_reliable: self.mincore_reliable,
        }
    }
}

impl Graph {
    /// An empty in-memory graph, for tests and constructors.
    pub fn empty() -> Graph {
        Graph {
            graph_id: [0; 16],
            car_ways: &[],
            car_signs: &[],
            car_exits: &[],
            car_exit_index: OnceLock::new(),
            car_turn_bans: &[],
            car_via_states: &[],
            car_via_turns: &[],
            car_via_back: &[],
            car_via_clones: &[],
            car_ends: &[],
            car_islands: &[],
            rider_ways: &[],
            bike_ends: &[],
            foot_ends: &[],
            rider_end_bits: &[],
            rider_islands: &[],
            rider_area_bits: OnceLock::new(),
            car_roads: true,
            coverage: &[],
            coverage_bbox: &[],
            area: &[],
            cross_streets: &[],
            cross_bridges: &[],
            cross_lights: &[],
            cross_stops: &[],
            near_signals: &[],
            node_coord: &[],
            node_flags: &[],
            node_osm: &[],
            layout: GraphLayout::V4 {
                edge_from: &[],
                edge_to: &[],
                edge_way: &[],
                edge_len: &[],
                edge_climb: &[],
                ways: &[],
            },
            edge_geom: &[],
            geom: &[],
            geom_ele: &[],
            first_out: &[],
            arc_de: &[],
            turn_bans: &[],
            via_states: &[],
            via_turns: &[],
            via_back: &[],
            via_clones: &[],
            de_bearing: &[],
            way_flags: &[],
            ferries: &[],
            way_sides: &[],
            facility_facts: &[],
            riding_speeds: &[],
            street_context: &[],
            street_context_bits: OnceLock::new(),
            context_geom: &[],
            str_offsets: &[],
            str_bytes: &[],
            meta: &[],
            snap: &[],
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
        }
    }

    /// The canonical 32-character lowercase hex string for this graph's `graph_id`.
    pub fn graph_id_hex(&self) -> String {
        sha256::hex(&self.graph_id)
    }

    /// Canonical 32-character lowercase hex SHA-256 prefix (first 16 bytes) of
    /// `edge_area`, cached once per graph for the current slice.
    pub fn edge_area_hash(&self) -> std::borrow::Cow<'_, str> {
        let key = (
            if self.edge_area.is_empty() { 0 } else { self.edge_area.as_ptr() as usize },
            self.edge_area.len(),
        );
        let cached = self
            .edge_area_hash_cache
            .get_or_init(|| (key.0, key.1, sha256::hex(&sha256::digest(self.edge_area)[..16])));
        if (cached.0, cached.1) == key {
            std::borrow::Cow::Borrowed(&cached.2)
        } else {
            std::borrow::Cow::Owned(sha256::hex(&sha256::digest(self.edge_area)[..16]))
        }
    }

    /// Explicit ferry metadata for a way, when present.
    #[inline]
    pub fn ferry(&self, way: u32) -> Option<&'static FerryInfo> {
        self.ferries.binary_search_by_key(&way, |f| f.way).ok().map(|i| &self.ferries[i])
    }

    /// Extended 32-bit way flags for a way (0 when `way_flags` is empty in synthetic graphs).
    #[inline]
    pub fn way_flag_bits(&self, way: u32) -> u32 {
        self.way_flags.get(way as usize).copied().unwrap_or(0)
    }

    /// Extended 32-bit way flags for the way of a directed edge (works on both v4 and v5 graphs).
    #[inline]
    pub fn way_flags_of_de(&self, de: u32) -> u32 {
        self.way_flag_bits(self.edge_way((de >> 1) as usize))
    }

    /// Raw longitude extent, in degrees. Above 180, local geometry may cross
    /// the date line.
    pub fn longitude_span(&self) -> f64 {
        if let Some(b) = self.coverage_bbox.first() {
            return (i64::from(b[2]) - i64::from(b[0])) as f64 * 1e-7;
        }
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        for p in self.geom.iter().chain(self.node_coord) {
            lo = lo.min(p[0]);
            hi = hi.max(p[0]);
        }
        if lo > hi { 0.0 } else { (i64::from(hi) - i64::from(lo)) as f64 * 1e-7 }
    }

    /// The already-mapped search, answer, and areas sections on this graph, for
    /// residency reporting without re-opening or double-mapping the files.
    ///
    /// On `SWMAP005`, leaves `ways_cold`, `str_offsets`, `str_bytes`,
    /// `edge_geom`, `geom`, `geom_ele`, and `node_osm` unpinned/cold.
    pub fn pinned_sections(&self) -> Vec<&'static [u8]> {
        let mut out: Vec<&'static [u8]> = vec![
            bytemuck::cast_slice(self.node_coord),
            bytemuck::cast_slice(self.node_flags),
            bytemuck::cast_slice(self.first_out),
            bytemuck::cast_slice(self.arc_de),
        ];
        match self.layout {
            GraphLayout::V4 {
                edge_from,
                edge_to,
                edge_way,
                edge_len,
                edge_climb,
                ways,
            } => {
                out.extend_from_slice(&[
                    bytemuck::cast_slice(edge_from),
                    bytemuck::cast_slice(edge_to),
                    bytemuck::cast_slice(edge_way),
                    bytemuck::cast_slice(edge_len),
                    bytemuck::cast_slice(edge_climb),
                    bytemuck::cast_slice(self.de_bearing),
                    bytemuck::cast_slice(ways),
                ]);
            }
            GraphLayout::V5 {
                edges_hot,
                edge_climb_q,
                ways_hot,
                ..
            } => {
                out.extend_from_slice(&[
                    bytemuck::cast_slice(edges_hot),
                    bytemuck::cast_slice(edge_climb_q),
                    bytemuck::cast_slice(self.de_bearing),
                    bytemuck::cast_slice(ways_hot),
                ]);
            }
        }
        out.extend_from_slice(&[
            bytemuck::cast_slice(self.ferries),
            bytemuck::cast_slice(self.turn_bans),
            bytemuck::cast_slice(self.via_states),
            bytemuck::cast_slice(self.via_turns),
            bytemuck::cast_slice(self.via_back),
            bytemuck::cast_slice(self.via_clones),
            bytemuck::cast_slice(self.near_signals),
            bytemuck::cast_slice(self.cross_stops),
            bytemuck::cast_slice(self.riding_speeds),
            bytemuck::cast_slice(self.facility_facts),
            self.snap,
            bytemuck::cast_slice(self.cross_streets),
        ]);
        if !self.is_v5() {
            out.push(bytemuck::cast_slice(self.str_offsets));
            out.push(self.str_bytes);
        }
        out.extend_from_slice(&[
            bytemuck::cast_slice(self.street_context),
            bytemuck::cast_slice(self.context_geom),
            bytemuck::cast_slice(self.cross_bridges),
            bytemuck::cast_slice(self.cross_lights),
        ]);
        if !self.edge_area.is_empty() {
            out.push(self.edge_area);
        }
        if !self.path_names.is_empty() {
            out.push(bytemuck::cast_slice(self.path_names));
        }
        if !self.sights.is_empty() {
            out.push(bytemuck::cast_slice(self.sights));
        }
        out.retain(|s| !s.is_empty());
        out
    }

    /// An unnamed path's streets, if it has any.
    pub fn path_name(&self, e: u32) -> Option<&PathName> {
        self.path_names.binary_search_by_key(&e, |p| p.edge).ok().map(|i| &self.path_names[i])
    }

    #[inline]
    fn context(&self, edge: u32) -> Option<&[u32; 3]> {
        if self.street_context.is_empty() {
            return None;
        }
        if self.street_context.len() > 8 {
            let bits = self.street_context_bits.get_or_init(|| {
                let max_word = self.street_context.iter().map(|c| (c[0] as usize) >> 5).max().unwrap_or(0);
                let words = self.n_edges().div_ceil(32).max(max_word + 1);
                let mut bits = vec![0u32; words];
                for &[e, _, _] in self.street_context {
                    bits[(e as usize) >> 5] |= 1u32 << (e & 31);
                }
                bits
            });
            if bits.get((edge as usize) >> 5).is_none_or(|&w| w & (1u32 << (edge & 31)) == 0) {
                return None;
            }
        }
        self.street_context.binary_search_by_key(&edge, |c| c[0]).ok().map(|i| &self.street_context[i])
    }

    /// Keep whole-street measurements when a private entrance splits a street.
    pub fn street_points(&self, edge: usize) -> &[[i32; 2]] {
        self.context(edge as u32)
            .map_or_else(|| self.edge_points(edge), |c| &self.context_geom[c[1] as usize..c[2] as usize])
    }

    /// The street a direction's stretch was split from, if a private entrance split it.
    #[inline]
    pub fn street_context_id(&self, de: u32) -> Option<u32> {
        self.context(de >> 1).map(|c| c[1])
    }

    pub fn same_street_context(&self, a: u32, b: u32) -> bool {
        self.context(a >> 1).zip(self.context(b >> 1)).is_some_and(|(a, b)| a[1] == b[1])
    }

    /// Sidewalks on the OSM way's left and right. Swap the pair when walking
    /// against the way. Missing facts and future encodings stay unknown.
    pub fn way_sides(&self, way: u32) -> (Side, Side) {
        let byte = self.way_sides.get(way as usize).copied().unwrap_or(0);
        if byte & 0xf0 != 0 {
            return (Side::Unknown, Side::Unknown);
        }
        (Side::from_bits(byte), Side::from_bits(byte >> 2))
    }

    /// Facts of the attached facility used in this direction when `way` and its
    /// raw `infra` byte are already loaded.
    #[inline(always)]
    pub fn facility_of(&self, way: u32, infra: u8, de: u32) -> Option<&FacilityFacts> {
        if self.facility_facts.is_empty() {
            return None;
        }
        let dir_infra = if infra & crate::kinds::INFRA_BY_DIRECTION == 0 {
            infra
        } else if de & 1 == 1 {
            (infra >> 3) & 7
        } else {
            infra & 7
        };
        if !matches!(dir_infra, crate::kinds::INFRA_PAINT | crate::kinds::INFRA_PROTECTED) {
            return None;
        }
        let key = (way, (de & 1) as u8);
        self.facility_facts
            .binary_search_by_key(&key, |s| (s.way, s.against))
            .ok()
            .map(|i| &self.facility_facts[i])
    }

    /// Facts of the attached facility used in this direction, if mapped.
    #[inline]
    pub fn facility(&self, de: u32) -> Option<&FacilityFacts> {
        if self.facility_facts.is_empty() {
            return None;
        }
        let e = (de >> 1) as usize;
        let (way, infra) = match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = edges_hot[e].way;
                (w, ways_hot[w as usize].infra)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = edge_way[e];
                (w, ways[w as usize].infra)
            }
        };
        self.facility_of(way, infra, de)
    }

    /// The speed of riding a normally pushed path when `way`, `infra`, and
    /// default bike speeds are already loaded.
    #[inline]
    pub fn riding_speed_of(&self, way: u32, infra: u8, speed_fwd: f32, speed_bwd: f32, de: u32) -> f32 {
        let speed = self.riding_speeds.binary_search_by_key(&way, |s| s.way).ok().map(|i| &self.riding_speeds[i]);
        match (speed, de & 1 == 1) {
            (Some(s), true) => s.bwd,
            (Some(s), false) => s.fwd,
            (None, true) => self.facility_of(way, infra, de).map_or(speed_bwd, |f| f.speed),
            (None, false) => self.facility_of(way, infra, de).map_or(speed_fwd, |f| f.speed),
        }
    }

    /// The speed of riding a normally pushed path, before hills.
    pub fn riding_speed(&self, de: u32) -> f32 {
        let way = self.edge_way((de >> 1) as usize);
        let wi = self.way_hot(way);
        self.riding_speed_of(way, wi.infra, wi.bike_speed_fwd, wi.bike_speed_bwd, de)
    }

    /// A stretch's graph areas (0 when the graph has none).
    #[inline]
    pub fn area(&self, e: usize) -> u8 {
        self.edge_area.get(e).copied().unwrap_or(0)
    }

    /// What the graph was built from (format, built_at, osm_as_of, elevation...).
    pub fn meta(&self) -> serde_json::Value {
        serde_json::from_slice(self.meta).unwrap_or(serde_json::Value::Null)
    }
    /// Binary format version of this loaded graph (`4` or `5`).
    #[inline(always)]
    pub fn format(&self) -> u32 {
        match self.layout {
            GraphLayout::V4 { .. } => FORMAT,
            GraphLayout::V5 { .. } => FORMAT_V5,
        }
    }
    /// Whether this graph uses the `SWMAP005` hot/cold layout.
    #[inline(always)]
    pub fn is_v5(&self) -> bool {
        matches!(self.layout, GraphLayout::V5 { .. })
    }
    #[inline(always)]
    pub fn n_nodes(&self) -> usize {
        self.node_coord.len()
    }
    #[inline(always)]
    pub fn n_edges(&self) -> usize {
        match self.layout {
            GraphLayout::V4 { edge_from, .. } => edge_from.len(),
            GraphLayout::V5 { edges_hot, .. } => edges_hot.len(),
        }
    }
    #[inline(always)]
    pub fn n_ways(&self) -> usize {
        match self.layout {
            GraphLayout::V4 { ways, .. } => ways.len(),
            GraphLayout::V5 { ways_hot, .. } => ways_hot.len(),
        }
    }
    /// All hot per-stretch fields (`from`, `to`, `way`, `len`) in one value.
    /// On `SWMAP005` this is a single 16-byte load from one cache line.
    #[inline(always)]
    pub fn hot_edge(&self, e: usize) -> HotEdge {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => edges_hot[e],
            GraphLayout::V4 {
                edge_from,
                edge_to,
                edge_way,
                edge_len,
                ..
            } => HotEdge {
                from: edge_from[e],
                to: edge_to[e],
                way: edge_way[e],
                len: edge_len[e],
            },
        }
    }
    #[inline(always)]
    pub fn edge_from(&self, e: usize) -> u32 {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => edges_hot[e].from,
            GraphLayout::V4 { edge_from, .. } => edge_from[e],
        }
    }
    #[inline(always)]
    pub fn edge_to(&self, e: usize) -> u32 {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => edges_hot[e].to,
            GraphLayout::V4 { edge_to, .. } => edge_to[e],
        }
    }
    #[inline(always)]
    pub fn edge_way(&self, e: usize) -> u32 {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => edges_hot[e].way,
            GraphLayout::V4 { edge_way, .. } => edge_way[e],
        }
    }
    #[inline(always)]
    pub fn edge_len(&self, e: usize) -> f32 {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => edges_hot[e].len,
            GraphLayout::V4 { edge_len, .. } => edge_len[e],
        }
    }
    /// `(way, len)` for a stretch without touching `edge_from` or `edge_to` on v4.
    #[inline(always)]
    pub fn edge_way_len(&self, e: usize) -> (u32, f32) {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => {
                let he = edges_hot[e];
                (he.way, he.len)
            }
            GraphLayout::V4 { edge_way, edge_len, .. } => (edge_way[e], edge_len[e]),
        }
    }
    /// `(tail, head)` endpoints of a direction in a single layout branch.
    #[inline(always)]
    pub fn endpoints(&self, de: u32) -> (u32, u32) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => {
                let he = edges_hot[e];
                if de & 1 == 0 { (he.from, he.to) } else { (he.to, he.from) }
            }
            GraphLayout::V4 { edge_from, edge_to, .. } => {
                if de & 1 == 0 {
                    (edge_from[e], edge_to[e])
                } else {
                    (edge_to[e], edge_from[e])
                }
            }
        }
    }
    #[inline(always)]
    pub fn edge_climb(&self, e: usize) -> Climb {
        match self.layout {
            GraphLayout::V5 { edge_climb_q, .. } => edge_climb_q[e].to_climb(),
            GraphLayout::V4 { edge_climb, .. } => edge_climb[e],
        }
    }
    #[inline(always)]
    pub fn head(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => {
                let he = edges_hot[e];
                if de & 1 == 0 { he.to } else { he.from }
            }
            GraphLayout::V4 { edge_from, edge_to, .. } => {
                if de & 1 == 0 {
                    edge_to[e]
                } else {
                    edge_from[e]
                }
            }
        }
    }
    #[inline(always)]
    pub fn tail(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => {
                let he = edges_hot[e];
                if de & 1 == 0 { he.from } else { he.to }
            }
            GraphLayout::V4 { edge_from, edge_to, .. } => {
                if de & 1 == 0 {
                    edge_from[e]
                } else {
                    edge_to[e]
                }
            }
        }
    }
    #[inline(always)]
    pub fn out_arcs(&self, v: u32) -> &'static [u32] {
        &self.arc_de[self.first_out[v as usize] as usize..self.first_out[v as usize + 1] as usize]
    }
    /// Hot per-way routing facts (32 B on `SWMAP005`; never touches `ways_cold`).
    #[inline(always)]
    pub fn way_hot(&self, way: u32) -> HotWay {
        match self.layout {
            GraphLayout::V5 { ways_hot, .. } => ways_hot[way as usize],
            GraphLayout::V4 { ways, .. } => HotWay::from_way_info_hot(&ways[way as usize]),
        }
    }
    /// Hot per-way routing facts for a direction (single format branch).
    #[inline(always)]
    pub fn way_hot_of(&self, de: u32) -> HotWay {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize],
            GraphLayout::V4 { edge_way, ways, .. } => HotWay::from_way_info_hot(&ways[edge_way[e] as usize]),
        }
    }
    /// Traffic stress level for a way (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_level(&self, way: u32) -> u8 {
        match self.layout {
            GraphLayout::V5 { ways_hot, .. } => ways_hot[way as usize].level(),
            GraphLayout::V4 { ways, .. } => ways[way as usize].level,
        }
    }
    /// Traffic stress level for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_level_of(&self, de: u32) -> u8 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].level(),
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].level,
        }
    }
    /// Primary `flags` byte for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_flags_of(&self, de: u32) -> u8 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].flags,
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].flags,
        }
    }
    /// Secondary `flags2` byte for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_flags2_of(&self, de: u32) -> u8 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].flags2,
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].flags2,
        }
    }
    /// Tertiary `flags3` byte for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_flags3_of(&self, de: u32) -> u8 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].flags3,
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].flags3,
        }
    }
    /// Raw `infra` byte for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_infra_of(&self, de: u32) -> u8 {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].infra,
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].infra,
        }
    }
    /// Road class for a way (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_rc(&self, way: u32) -> RoadClass {
        match self.layout {
            GraphLayout::V5 { ways_hot, .. } => ways_hot[way as usize].rc(),
            GraphLayout::V4 { ways, .. } => ways[way as usize].rc(),
        }
    }
    /// Road class for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_rc_of(&self, de: u32) -> RoadClass {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].rc(),
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].rc(),
        }
    }
    /// Surface string ID for a way without constructing `ColdWay` on v4.
    #[inline(always)]
    pub fn way_surface(&self, way: u32) -> u32 {
        match self.layout {
            GraphLayout::V5 { ways_cold, .. } => ways_cold[way as usize].surface,
            GraphLayout::V4 { ways, .. } => ways[way as usize].surface,
        }
    }
    /// Tests a bit in `flags` for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_has_flag_of(&self, de: u32, flag: u8) -> bool {
        self.way_flags_of(de) & flag != 0
    }
    /// Tests a bit in `flags2` for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_has2_of(&self, de: u32, flag: u8) -> bool {
        self.way_flags2_of(de) & flag != 0
    }
    /// Tests a bit in `flags3` for a direction (zero `HotWay` packing on v4).
    #[inline(always)]
    pub fn way_has3_of(&self, de: u32, flag: u8) -> bool {
        self.way_flags3_of(de) & flag != 0
    }
    /// Whether walking tracks left/right sides on this direction's way
    /// (single layout branch, short-circuits on `level < MODERATE`).
    #[inline(always)]
    pub fn way_is_sided_of(&self, de: u32) -> bool {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = &ways_hot[edges_hot[e].way as usize];
                w.level() >= crate::kinds::MODERATE && !w.rc().is_path() && !w.has2(W2_CROSSING) && !w.has(W_FERRY)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = &ways[edge_way[e] as usize];
                w.level >= crate::kinds::MODERATE && !w.rc().is_path() && !w.has2(W2_CROSSING) && !w.has(W_FERRY)
            }
        }
    }
    /// Whether this direction's way is a closed non-trunk car-only road.
    #[inline(always)]
    pub fn way_is_car_only_non_trunk_of(&self, de: u32) -> bool {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => ways_hot[edges_hot[e].way as usize].is_car_only_non_trunk(),
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize].is_car_only_non_trunk(),
        }
    }
    /// `(level, infra, flags, flags2)` for a junction arm in a single lookup.
    #[inline(always)]
    pub fn way_turn_arm_of(&self, de: u32) -> (u8, u8, u8, u8) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = &ways_hot[edges_hot[e].way as usize];
                (w.level(), w.infra, w.flags, w.flags2)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = &ways[edge_way[e] as usize];
                (w.level, w.infra, w.flags, w.flags2)
            }
        }
    }
    /// `(level, infra, flags, flags2, flags3)` for an incoming junction arm.
    #[inline(always)]
    pub fn way_turn_in_of(&self, de: u32) -> (u8, u8, u8, u8, u8) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = &ways_hot[edges_hot[e].way as usize];
                (w.level(), w.infra, w.flags, w.flags2, w.flags3)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = &ways[edge_way[e] as usize];
                (w.level, w.infra, w.flags, w.flags2, w.flags3)
            }
        }
    }
    /// `(road_class, level, flags2)` for walk crossing checks in a single lookup.
    #[inline(always)]
    pub fn way_walk_facts_of(&self, de: u32) -> (RoadClass, u8, u8) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = &ways_hot[edges_hot[e].way as usize];
                (w.rc(), w.level(), w.flags2)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = &ways[edge_way[e] as usize];
                (w.rc(), w.level, w.flags2)
            }
        }
    }
    /// `(flags, flags3)` for car junction entry in a single lookup.
    #[inline(always)]
    pub fn way_car_turn_in_of(&self, de: u32) -> (u8, u8) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let w = &ways_hot[edges_hot[e].way as usize];
                (w.flags, w.flags3)
            }
            GraphLayout::V4 { edge_way, ways, .. } => {
                let w = &ways[edge_way[e] as usize];
                (w.flags, w.flags3)
            }
        }
    }
    /// Both `HotEdge` and `HotWay` for a direction in a single format branch.
    #[inline(always)]
    pub fn edge_and_way_hot(&self, de: u32) -> (HotEdge, HotWay) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let he = edges_hot[e];
                (he, ways_hot[he.way as usize])
            }
            GraphLayout::V4 {
                edge_from,
                edge_to,
                edge_way,
                edge_len,
                ways,
                ..
            } => {
                let way = edge_way[e];
                (
                    HotEdge {
                        from: edge_from[e],
                        to: edge_to[e],
                        way,
                        len: edge_len[e],
                    },
                    HotWay::from_way_info_hot(&ways[way as usize]),
                )
            }
        }
    }
    /// Cold per-way display/metadata fields (`osm_id`, `name`, `ref_`, `surface`).
    #[inline(always)]
    pub fn way_cold(&self, way: u32) -> ColdWay {
        match self.layout {
            GraphLayout::V5 { ways_cold, .. } => ways_cold[way as usize],
            GraphLayout::V4 { ways, .. } => ColdWay::from_way_info(&ways[way as usize]),
        }
    }
    /// Cold per-way display/metadata fields for a direction.
    #[inline(always)]
    pub fn way_cold_of(&self, de: u32) -> ColdWay {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edges_hot, ways_cold, .. } => ways_cold[edges_hot[e].way as usize],
            GraphLayout::V4 { edge_way, ways, .. } => ColdWay::from_way_info(&ways[edge_way[e] as usize]),
        }
    }
    /// Full `WayInfo` for a way (cold + hot; use `way_hot` in search hot paths).
    #[inline(always)]
    pub fn way_info(&self, way: u32) -> WayInfo {
        match self.layout {
            GraphLayout::V4 { ways, .. } => ways[way as usize],
            GraphLayout::V5 { ways_hot, ways_cold, .. } => ways_hot[way as usize].to_way_info(ways_cold[way as usize]),
        }
    }
    /// Full `WayInfo` for a direction (cold + hot; use `way_hot_of` in search hot paths).
    #[inline(always)]
    pub fn way_of(&self, de: u32) -> WayInfo {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V4 { edge_way, ways, .. } => ways[edge_way[e] as usize],
            GraphLayout::V5 {
                edges_hot,
                ways_hot,
                ways_cold,
                ..
            } => {
                let w = edges_hot[e].way as usize;
                ways_hot[w].to_way_info(ways_cold[w])
            }
        }
    }
    /// Precomputed surface roughness when baked into `SWMAP005` `HotWay`;
    /// `None` on `SWMAP004` (caller falls back to string-table lookup).
    #[inline(always)]
    pub fn way_is_rough_baked(&self, way: u32) -> Option<bool> {
        match self.layout {
            GraphLayout::V5 { ways_hot, .. } => Some(ways_hot[way as usize].is_rough()),
            GraphLayout::V4 { .. } => None,
        }
    }
    /// Whether two ways share the same non-empty street name ID.
    /// On `SWMAP005`, uses `HotWay::name_tag` to reject unnamed or mismatched
    /// streets without reading `ways_cold`, `str_offsets`, or `str_bytes`.
    #[inline(always)]
    pub fn same_nonempty_name(&self, wa: u32, wb: u32) -> bool {
        match self.layout {
            GraphLayout::V5 { ways_hot, ways_cold, .. } => {
                let ta = ways_hot[wa as usize].name_tag;
                if ta == 0 {
                    return false;
                }
                if wa == wb {
                    return true;
                }
                if ta != ways_hot[wb as usize].name_tag {
                    return false;
                }
                ways_cold[wa as usize].name == ways_cold[wb as usize].name
            }
            GraphLayout::V4 { ways, .. } => {
                let na = ways[wa as usize].name;
                na == ways[wb as usize].name && !self.name_is_empty(na)
            }
        }
    }
    /// Iterator over full `WayInfo` records (post-search tools and tests).
    pub fn ways_iter(&self) -> impl ExactSizeIterator<Item = WayInfo> + '_ {
        (0..self.n_ways() as u32).map(|w| self.way_info(w))
    }
    /// Replace v4 edge arrays on a synthetic test graph (panics if v5).
    pub fn set_v4_edges(&mut self, from: &'static [u32], to: &'static [u32], way: &'static [u32], len: &'static [f32], climb: &'static [Climb]) {
        let ways = match self.layout {
            GraphLayout::V4 { ways, .. } => ways,
            GraphLayout::V5 { .. } => panic!("set_v4_edges called on a v5 graph"),
        };
        self.layout = GraphLayout::V4 {
            edge_from: from,
            edge_to: to,
            edge_way: way,
            edge_len: len,
            edge_climb: climb,
            ways,
        };
    }
    /// Replace v4 `ways` slice on a synthetic test graph (panics if v5).
    pub fn set_v4_ways(&mut self, new_ways: &'static [WayInfo]) {
        match &mut self.layout {
            GraphLayout::V4 { ways, .. } => *ways = new_ways,
            GraphLayout::V5 { .. } => panic!("set_v4_ways called on a v5 graph"),
        }
    }
    /// Replace v4 `edge_way` slice on a synthetic test graph (panics if v5).
    pub fn set_v4_edge_way(&mut self, new_edge_way: &'static [u32]) {
        match &mut self.layout {
            GraphLayout::V4 { edge_way, .. } => *edge_way = new_edge_way,
            GraphLayout::V5 { .. } => panic!("set_v4_edge_way called on a v5 graph"),
        }
    }
    /// Replace v4 `edge_len` slice on a synthetic test graph (panics if v5).
    pub fn set_v4_edge_len(&mut self, new_edge_len: &'static [f32]) {
        match &mut self.layout {
            GraphLayout::V4 { edge_len, .. } => *edge_len = new_edge_len,
            GraphLayout::V5 { .. } => panic!("set_v4_edge_len called on a v5 graph"),
        }
    }
    /// Direct slice of v4 `WayInfo` records when loaded from `SWMAP004`.
    #[inline(always)]
    pub fn v4_ways(&self) -> Option<&'static [WayInfo]> {
        match self.layout {
            GraphLayout::V4 { ways, .. } => Some(ways),
            GraphLayout::V5 { .. } => None,
        }
    }
    /// Direct slice of `HotEdge` records when loaded from `SWMAP005`.
    #[inline(always)]
    pub fn v5_edges_hot(&self) -> Option<&'static [HotEdge]> {
        match self.layout {
            GraphLayout::V5 { edges_hot, .. } => Some(edges_hot),
            GraphLayout::V4 { .. } => None,
        }
    }
    /// Bearing pair `[out_cdeg, in_cdeg]` for direction `de`.
    #[inline(always)]
    pub fn de_bearing(&self, de: usize) -> [u16; 2] {
        self.de_bearing[de]
    }
    pub fn coord(&self, v: u32) -> [f64; 2] {
        let c = self.node_coord[v as usize];
        [to_deg(c[0]), to_deg(c[1])]
    }
    pub fn name(&self, id: u32) -> &'static str {
        let (a, b) = (self.str_offsets[id as usize] as usize, self.str_offsets[id as usize + 1] as usize);
        std::str::from_utf8(&self.str_bytes[a..b]).unwrap_or("")
    }
    /// Whether `name(id)` is "": no bytes, or bytes that aren't UTF-8. An
    /// empty name is answered from its offsets alone.
    #[inline]
    pub fn name_is_empty(&self, id: u32) -> bool {
        let (a, b) = (self.str_offsets[id as usize] as usize, self.str_offsets[id as usize + 1] as usize);
        a == b || std::str::from_utf8(&self.str_bytes[a..b]).is_err()
    }
    /// An edge's point elevations in metres (NaN where unknown), from `edge_from` to `edge_to`.
    pub fn edge_ele(&self, e: usize) -> Vec<f32> {
        self.geom_ele[self.edge_geom[e] as usize..self.edge_geom[e + 1] as usize]
            .iter()
            .map(|&z| if z == i16::MIN { f32::NAN } else { z as f32 / 10.0 })
            .collect()
    }
    /// An edge's points, from `edge_from` to `edge_to`.
    pub fn edge_points(&self, e: usize) -> &'static [[i32; 2]] {
        &self.geom[self.edge_geom[e] as usize..self.edge_geom[e + 1] as usize]
    }
    /// A direction's points, in the order travelled (lon, lat degrees).
    pub fn de_points(&self, de: u32) -> Vec<[f64; 2]> {
        let pts = self.edge_points((de >> 1) as usize);
        let mut out: Vec<[f64; 2]> = pts.iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
        if de & 1 == 1 {
            out.reverse();
        }
        out
    }
    #[inline(always)]
    pub fn bearing_out(&self, de: u32) -> f64 {
        self.de_bearing[de as usize][0] as f64 / 100.0
    }
    #[inline(always)]
    pub fn bearing_in(&self, de: u32) -> f64 {
        self.de_bearing[de as usize][1] as f64 / 100.0
    }
    /// The average slope (%) travelling this direction.
    #[inline(always)]
    pub fn avg_slope(&self, de: u32) -> f32 {
        let e = (de >> 1) as usize;
        let s = match self.layout {
            GraphLayout::V5 { edge_climb_q, .. } => edge_climb_q[e].avg_slope(),
            GraphLayout::V4 { edge_climb, .. } => edge_climb[e].avg_slope,
        };
        if de & 1 == 0 { s } else { -s }
    }
    /// The climb travelling this direction: (up, down, average slope %, steepest 30 m %).
    #[inline(always)]
    pub fn climb(&self, de: u32) -> (f32, f32, f32, f32) {
        let e = (de >> 1) as usize;
        match self.layout {
            GraphLayout::V5 { edge_climb_q, .. } => edge_climb_q[e].climb_dir(de & 1 == 1),
            GraphLayout::V4 { edge_climb, .. } => {
                let c = &edge_climb[e];
                if de & 1 == 0 {
                    (c.up, c.down, c.avg_slope, c.max_up_fwd)
                } else {
                    (c.down, c.up, -c.avg_slope, c.max_up_bwd)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::iso8601(1_791_850_000), "2026-10-13T00:06:40Z");
        assert_eq!(super::iso8601(951_782_400), "2000-02-29T00:00:00Z", "a leap day");
        assert_eq!(super::iso8601(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(super::iso8601(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn street_context_bitset_matches_linear_scan() {
        // Use > 8 entries so the lazy `street_context_bits` path activates, covering
        // u32 word boundaries (0, 31, 32, 63, 64, 95, 96).
        let mut g = super::Graph::empty();
        g.set_v4_edges(
            Box::leak(vec![0u32; 120].into_boxed_slice()),
            &[],
            &[],
            Box::leak(vec![10.0f32; 120].into_boxed_slice()),
            &[],
        );
        let entries: Vec<[u32; 3]> = [0u32, 1, 15, 31, 32, 33, 63, 64, 95, 96, 119]
            .into_iter()
            .enumerate()
            .map(|(i, e)| [e, (i as u32 / 2) * 10, (i as u32 / 2) * 10 + 2])
            .collect();
        g.street_context = Box::leak(entries.clone().into_boxed_slice());
        for e in 0..120u32 {
            let expected = entries.iter().find(|c| c[0] == e).map(|c| c[1]);
            assert_eq!(g.street_context_id(e * 2), expected, "edge {e} fwd");
            assert_eq!(g.street_context_id(e * 2 + 1), expected, "edge {e} bwd");
        }
        assert!(g.same_street_context(0, 2));
        assert!(!g.same_street_context(0, 4));
        assert!(!g.same_street_context(0, 30));
        assert!(g.street_context_bits.get().is_some());
    }

    #[test]
    fn street_context_bitset_handles_empty_edge_from() {
        let mut g = super::Graph::empty();
        let entries: Vec<[u32; 3]> = [0u32, 3, 17, 31, 32, 48, 63, 64, 95, 96, 128]
            .into_iter()
            .enumerate()
            .map(|(i, e)| [e, i as u32 * 10, i as u32 * 10 + 2])
            .collect();
        g.street_context = Box::leak(entries.clone().into_boxed_slice());
        assert_eq!(g.n_edges(), 0);
        for &[e, id, _] in &entries {
            assert_eq!(g.street_context_id(e * 2), Some(id));
        }
        assert_eq!(g.street_context_id(2 * 2), None);
        assert_eq!(g.street_context_id(200 * 2), None);
    }

    #[test]
    fn grade_of_score_bounds_and_saturation() {
        assert_eq!(super::grade_of_score(f32::NAN), 0);
        assert_eq!(super::grade_of_score(f32::NEG_INFINITY), 0);
        assert_eq!(super::grade_of_score(-1.0), 0);
        assert_eq!(super::grade_of_score(3.9), 0);
        assert_eq!(super::grade_of_score(4.0), 1);
        assert_eq!(super::grade_of_score(4.9), 1);
        assert_eq!(super::grade_of_score(5.0), 2);
        assert_eq!(super::grade_of_score(10.0), super::SIGHT_GRADES);
        assert_eq!(super::grade_of_score(258.9), super::SIGHT_GRADES);
        assert_eq!(super::grade_of_score(259.0), super::SIGHT_GRADES);
        assert_eq!(super::grade_of_score(1000.0), super::SIGHT_GRADES);
        assert_eq!(super::grade_of_score(f32::INFINITY), super::SIGHT_GRADES);
    }
}
